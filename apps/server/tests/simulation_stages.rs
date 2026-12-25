//! Simulation study stages: study bodies default to their part's material;
//! contacts are detected on request before a run, as one undoable edit; bodies are
//! meshed on request and runs reuse the cached mesh; a running mesh / solve job can be
//! stopped.

use std::time::{Duration, Instant};

use inventia_kernel::refresh_sketch_loops;
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureNode, PartBody, PartMaterial,
    ServerResponse, SimBody, SimBodyRef, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind,
    SimMeshSettings, SimulationResults, SimulationSource, SimulationStatus, SketchData, SketchPlaneRef, SketchSegment, StudioTabId,
    StudioTabKind,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn call(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> ServerResponse {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, req, 1).0
}

fn expect_error(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> String {
    match call(engine, tab, req) {
        ServerResponse::Error { message } => message,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn snap(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> DocumentSnapshot {
    match call(engine, tab, req) {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

/// Rectangle `x0..x1` x `-5..5` on the Top plane.
fn rect(id: u64, x0: f64, x1: f64) -> SketchData {
    let mut sk = SketchData::new(id, format!("Rect {id}"), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(x0, -5.0), DVec2::new(x1, -5.0), DVec2::new(x1, 5.0), DVec2::new(x0, 5.0)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk.curves = sk
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    refresh_sketch_loops(&mut sk);
    sk
}

fn extrude(id: u64, sketch_id: u64, depth_mm: f64) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: false,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

/// Planar face of `part` with outward normal `n` along X at coordinate `x`.
fn x_face(part: &PartBody, nx: f64, x: f64) -> FaceId {
    part.mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { origin, normal } if (normal.x - nx).abs() < 1e-6 && (origin.x - x).abs() < 1e-6))
        .map(|f| f.face_id)
        .expect("x face")
}

fn status(s: &DocumentSnapshot) -> SimulationStatus {
    s.simulation_run.as_ref().expect("simulation tab").status.clone()
}

fn wait_idle(engine: &mut ServerEngine, tab: StudioTabId) -> DocumentSnapshot {
    let deadline = Instant::now() + Duration::from_secs(300);
    while engine.simulation_running(tab) {
        assert!(Instant::now() < deadline, "simulation timed out");
        engine.poll_simulations();
        std::thread::sleep(Duration::from_millis(10));
    }
    snap(engine, tab, ClientRequest::GetSnapshot)
}

/// Meshes the study of `tab`; panics unless it is `Meshed`.
fn mesh(engine: &mut ServerEngine, tab: StudioTabId) -> DocumentSnapshot {
    let s = snap(engine, tab, ClientRequest::MeshSimulation { tab_id: tab });
    assert!(matches!(status(&s), SimulationStatus::Running { .. }), "{:?}", status(&s));
    let s = wait_idle(engine, tab);
    assert_eq!(status(&s), SimulationStatus::Meshed);
    s
}

/// Meshes (when the cached mesh is outdated) and runs the study of `tab` to the end; panics
/// unless it is `Done`.
fn solve(engine: &mut ServerEngine, tab: StudioTabId) -> SimulationResults {
    if snap(engine, tab, ClientRequest::GetSnapshot).simulation_run.unwrap().mesh.is_none() {
        mesh(engine, tab);
    }
    snap(engine, tab, ClientRequest::RunSimulation);
    let s = wait_idle(engine, tab);
    assert_eq!(status(&s), SimulationStatus::Done);
    s.simulation_run.unwrap().results.expect("results")
}

/// A 100 x 10 x 10 mm cantilever in the Part Studio and a Simulation tab holding it at x = 0
/// and pulling its tip down. Returns (part, study tab, body).
fn cantilever_study(engine: &mut ServerEngine) -> (PartBody, StudioTabId, SimBodyRef) {
    let (sk, ex) = (engine.alloc_id(), engine.alloc_id());
    snap(engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(rect(sk, 0.0, 100.0)) });
    let s = snap(engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(ex, sk, 10.0) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let material = Some(PartMaterial::aluminum_6061());
    let s = snap(engine, PART_TAB, ClientRequest::SetPartMaterial { part_ids: vec![s.parts[0].part_id], material });
    let part = s.parts[0].clone();
    let body = SimBodyRef::Part { part_id: part.part_id };
    let s = snap(engine, PART_TAB, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    let st = s.active_tab_id;
    snap(engine, st, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    snap(engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: None } });
    snap(engine, st, ClientRequest::SetSimulationMesh { mesh: SimMeshSettings { element_size_mm: Some(5.0), quadratic: true, refinements: vec![] } });
    let wall = SimFaceRef { body, face_id: x_face(&part, -1.0, 0.0) };
    snap(engine, st, ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![wall] } });
    let tip = SimFaceRef { body, face_id: x_face(&part, 1.0, 100.0) };
    let load = SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force { faces: vec![tip], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 100.0 },
    };
    snap(engine, st, ClientRequest::UpsertSimulationLoad { load });
    (part, st, body)
}

/// The yield strength the results were computed with (safety factor = yield / max von Mises).
fn yield_used(r: &SimulationResults) -> f64 {
    r.bodies[0].safety_factor.expect("stressed") * r.bodies[0].max_von_mises_mpa
}

#[test]
fn study_bodies_default_to_their_part_material() {
    let mut engine = ServerEngine::default();
    let (part, st, body) = cantilever_study(&mut engine);
    let s = snap(&mut engine, PART_TAB, ClientRequest::SetPartMaterial { part_ids: vec![part.part_id], material: None });
    assert_eq!(s.parts[0].material, None);

    // Neither the study nor the part names a material: the run says so instead of guessing one.
    let SimulationStatus::Error { message } = status(&snap(&mut engine, st, ClientRequest::RunSimulation)) else { panic!("run refused") };
    assert!(message.contains("has no material"), "{message}");

    // The part material is stored per part, undoable, and survives save / reopen.
    let steel = PartMaterial::steel();
    let s = snap(&mut engine, PART_TAB, ClientRequest::SetPartMaterial { part_ids: vec![part.part_id], material: Some(steel.clone()) });
    assert_eq!(s.parts[0].material, Some(steel.clone()));
    let s = snap(&mut engine, PART_TAB, ClientRequest::Undo);
    assert_eq!(s.parts[0].material, None);
    let s = snap(&mut engine, PART_TAB, ClientRequest::Redo);
    assert_eq!(s.parts[0].material, Some(steel.clone()));
    let reopened = ServerEngine::from_document_state(&engine.to_document_state(), None);
    let p = reopened.tabs.iter().find(|t| t.id == PART_TAB).unwrap().parts.iter().find(|p| p.part_id == part.part_id).unwrap();
    assert_eq!(p.material, Some(steel.clone()));

    // A body without a study material is solved with its part's material ...
    let r = solve(&mut engine, st);
    assert!((yield_used(&r) - steel.yield_strength_mpa).abs() < 1e-6 * steel.yield_strength_mpa, "{}", yield_used(&r));
    assert_eq!(snap(&mut engine, st, ClientRequest::GetSnapshot).simulation.unwrap().body(body).unwrap().material, None, "the study keeps no copy");

    // ... so changing the part material makes the results stale, and a new run uses it.
    let abs = PartMaterial::abs();
    snap(&mut engine, PART_TAB, ClientRequest::SetPartMaterial { part_ids: vec![part.part_id], material: Some(abs.clone()) });
    assert_eq!(status(&snap(&mut engine, st, ClientRequest::GetSnapshot)), SimulationStatus::Stale);
    let r = solve(&mut engine, st);
    assert!((yield_used(&r) - abs.yield_strength_mpa).abs() < 1e-6 * abs.yield_strength_mpa, "{}", yield_used(&r));

    // A study material overrides the part's.
    let alu = PartMaterial::aluminum_6061();
    snap(&mut engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(alu.clone()) } });
    let r = solve(&mut engine, st);
    assert!((yield_used(&r) - alu.yield_strength_mpa).abs() < 1e-6 * alu.yield_strength_mpa, "{}", yield_used(&r));
}

fn instance(id: u64, part_id: u32, grounded: bool) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: format!("I{id}"),
        source_tab_id: PART_TAB,
        source_part_id: part_id,
        translation_mm: [0.0; 3],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded,
        source_version_tag: None,
        sub: None,
    }
}

/// Two 50 mm blocks touching at x = 50, as two assembly instances, in a study held at x = 0
/// and loaded at x = 100. Returns (study tab, the touching face pair).
fn two_block_study(engine: &mut ServerEngine) -> (StudioTabId, (SimFaceRef, SimFaceRef)) {
    let ids: Vec<u64> = (0..4).map(|_| engine.alloc_id()).collect();
    for feature in [FeatureNode::Sketch(rect(ids[0], 0.0, 50.0)), extrude(ids[1], ids[0], 10.0), FeatureNode::Sketch(rect(ids[2], 50.0, 100.0)), extrude(ids[3], ids[2], 10.0)] {
        let s = snap(engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let s = snap(engine, PART_TAB, ClientRequest::GetSnapshot);
    let find = |x0: f64| s.parts.iter().find(|p| p.mesh.bounds.is_some_and(|b| (b.min.x as f64 - x0).abs() < 1e-3)).unwrap().clone();
    let (pa, pb) = (find(0.0), find(50.0));
    snap(engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(101, pa.part_id, true) });
    snap(engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(102, pb.part_id, false) });
    let (a, b) = (SimBodyRef::Instance { instance_id: 101 }, SimBodyRef::Instance { instance_id: 102 });
    let s = snap(engine, ASSY_TAB, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    let st = s.active_tab_id;
    snap(engine, st, ClientRequest::SetSimulationSource { source: SimulationSource::Assembly { tab_id: ASSY_TAB } });
    for body in [a, b] {
        snap(engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(PartMaterial::steel()) } });
    }
    snap(engine, st, ClientRequest::SetSimulationMesh { mesh: SimMeshSettings { element_size_mm: Some(5.0), quadratic: true, refinements: vec![] } });
    let wall = SimFaceRef { body: a, face_id: x_face(&pa, -1.0, 0.0) };
    snap(engine, st, ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![wall] } });
    let tip = SimFaceRef { body: b, face_id: x_face(&pb, 1.0, 100.0) };
    let load = SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force { faces: vec![tip], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 100.0 },
    };
    snap(engine, st, ClientRequest::UpsertSimulationLoad { load });
    (st, (SimFaceRef { body: a, face_id: x_face(&pa, 1.0, 50.0) }, SimFaceRef { body: b, face_id: x_face(&pb, -1.0, 50.0) }))
}

#[test]
fn contacts_are_detected_on_request_before_the_run() {
    let mut engine = ServerEngine::default();
    let (st, (fa, fb)) = two_block_study(&mut engine);
    let labels = |s: &DocumentSnapshot| s.history_log.iter().filter(|h| h.label.ends_with("Detect Contacts")).count();

    // Several bodies: Run is refused until contacts are detected; the run does not detect.
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Detect contacts"));
    assert!(!engine.simulation_running(st));
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert!(s.simulation.as_ref().unwrap().contacts.is_empty());
    assert_eq!(status(&s), SimulationStatus::NotRun);

    // Detection stores the touching pair as one undoable "Detect Contacts" edit.
    let s = snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    let contacts = s.simulation.as_ref().unwrap().contacts.clone();
    assert_eq!(contacts.len(), 1, "{contacts:?}");
    let sides = [contacts[0].faces_a.as_slice(), contacts[0].faces_b.as_slice()];
    assert!(contacts[0].auto_detected && sides.contains(&[fa].as_slice()) && sides.contains(&[fb].as_slice()));
    assert_eq!(labels(&s), 1);
    assert!(s.can_undo);
    // Detecting again finds the same pair: no new edit.
    let s = snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    assert_eq!((s.simulation.as_ref().unwrap().contacts.clone(), labels(&s)), (contacts.clone(), 1));

    // Undo removes the detected contacts, and Run needs a detection again.
    let s = snap(&mut engine, st, ClientRequest::Undo);
    assert!(s.simulation.as_ref().unwrap().contacts.is_empty());
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Detect contacts"));
    let s = snap(&mut engine, st, ClientRequest::Redo);
    assert_eq!(s.simulation.as_ref().unwrap().contacts, contacts);
    let r = solve(&mut engine, st);
    assert_eq!(r.bodies.len(), 2);

    // Moving an instance changes the geometry: detection is out of date again.
    let mut moved = instance(102, 0, false);
    let s = snap(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    moved.source_part_id = s.assembly_instances.iter().find(|i| i.instance_id == 102).unwrap().source_part_id;
    moved.translation_mm = [0.0, 0.0, 30.0];
    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: moved });
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Detect contacts"));
    let s = snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    assert!(s.simulation.as_ref().unwrap().contacts.is_empty(), "the blocks no longer touch");

    // Only Simulation tabs detect contacts.
    assert!(expect_error(&mut engine, PART_TAB, ClientRequest::DetectSimulationContacts { tab_id: PART_TAB }).contains("not a Simulation"));
}

#[test]
fn bodies_are_meshed_before_the_run_and_the_mesh_is_reused() {
    let mut engine = ServerEngine::default();
    let (_part, st, _body) = cantilever_study(&mut engine);

    // No mesh yet: Run is refused and changes nothing.
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Mesh the study first"));
    assert!(!engine.simulation_running(st));
    assert_eq!(status(&snap(&mut engine, st, ClientRequest::GetSnapshot)), SimulationStatus::NotRun);

    // Mesh: a preview per body, no solve.
    let s = mesh(&mut engine, st);
    let run = s.simulation_run.clone().unwrap();
    assert!(run.results.is_none());
    let preview = run.mesh.clone().expect("mesh preview");
    assert_eq!(preview.bodies.len(), 1);
    let b = &preview.bodies[0];
    assert!(b.is_consistent() && b.element_count > 0 && !b.display_triangles.is_empty() && !b.element_edges.is_empty());

    // Run reuses the cached mesh: no meshing stage, same nodes.
    let s = snap(&mut engine, st, ClientRequest::RunSimulation);
    let mut stages = vec![match status(&s) {
        SimulationStatus::Running { stage, .. } => stage,
        other => panic!("{other:?}"),
    }];
    let deadline = Instant::now() + Duration::from_secs(300);
    while engine.simulation_running(st) {
        assert!(Instant::now() < deadline);
        engine.poll_simulations();
        if let SimulationStatus::Running { stage, .. } = status(&snap(&mut engine, st, ClientRequest::GetSnapshot)) {
            stages.push(stage);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(stages.iter().all(|s| !s.starts_with("Meshing")), "{stages:?}");
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert_eq!(status(&s), SimulationStatus::Done);
    let r = s.simulation_run.as_ref().unwrap().results.clone().unwrap();
    assert_eq!((r.node_count, r.element_count), (preview.node_count(), preview.element_count()));
    assert_eq!(s.simulation_run.as_ref().unwrap().mesh.as_ref(), Some(&preview), "the preview stays");

    // Loads do not change the mesh: the next run needs no new mesh.
    let mut load = s.simulation.as_ref().unwrap().loads[0].clone();
    load.name = "Tip 2".into();
    let s = snap(&mut engine, st, ClientRequest::UpsertSimulationLoad { load });
    assert_eq!(status(&s), SimulationStatus::Stale);
    assert!(s.simulation_run.as_ref().unwrap().mesh.is_some());
    snap(&mut engine, st, ClientRequest::RunSimulation);
    assert_eq!(status(&wait_idle(&mut engine, st)), SimulationStatus::Done);

    // New mesh settings drop the mesh; Run is refused until it is meshed again.
    let settings = SimMeshSettings { element_size_mm: Some(4.0), quadratic: true, refinements: vec![] };
    let s = snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: settings });
    assert!(s.simulation_run.as_ref().unwrap().mesh.is_none());
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Mesh the study first"));
    let s = mesh(&mut engine, st);
    assert_ne!(s.simulation_run.as_ref().unwrap().mesh.as_ref().unwrap().element_count(), preview.element_count());

    // A source model change drops it too.
    let ps = snap(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    let mut feature = ps.features.iter().find(|f| matches!(f, FeatureNode::Extrude(_))).unwrap().clone();
    if let FeatureNode::Extrude(e) = &mut feature {
        e.depth_mm = 12.0;
    }
    snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert!(s.simulation_run.as_ref().unwrap().mesh.is_none());
    assert_ne!(status(&s), SimulationStatus::Meshed);
    assert!(expect_error(&mut engine, st, ClientRequest::RunSimulation).contains("Mesh the study first"));
}

/// Waits until every simulation worker thread has ended; panics after `secs`.
fn wait_workers_stopped(engine: &ServerEngine, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while engine.simulation_workers() > 0 {
        assert!(Instant::now() < deadline, "the cancelled worker did not stop within {secs} s");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn running_jobs_can_be_cancelled_and_keep_previous_results() {
    let mut engine = ServerEngine::default();
    let (_part, st, _body) = cantilever_study(&mut engine);
    let coarse = snap(&mut engine, st, ClientRequest::GetSnapshot).simulation.unwrap().mesh;
    let first = solve(&mut engine, st);
    wait_workers_stopped(&engine, 10);

    // Nothing running: nothing to cancel.
    assert!(expect_error(&mut engine, st, ClientRequest::CancelSimulation { tab_id: st }).contains("No simulation is running"));

    // A long meshing job (fine quadratic mesh) is stopped through the fea cancel flag.
    let fine = SimMeshSettings { element_size_mm: Some(0.6), quadratic: true, refinements: vec![] };
    snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: fine });
    let s = snap(&mut engine, st, ClientRequest::MeshSimulation { tab_id: st });
    assert!(matches!(status(&s), SimulationStatus::Running { .. }));
    assert_eq!(engine.simulation_workers(), 1);
    let started = Instant::now();
    let s = snap(&mut engine, st, ClientRequest::CancelSimulation { tab_id: st });
    assert_eq!(status(&s), SimulationStatus::Cancelled);
    assert!(!engine.simulation_running(st));
    assert_eq!(s.simulation_run.as_ref().unwrap().results.as_ref(), Some(&first), "previous results kept");
    wait_workers_stopped(&engine, 10);
    assert!(started.elapsed() < Duration::from_secs(10));
    engine.poll_simulations();
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert_eq!(status(&s), SimulationStatus::Cancelled, "a cancelled job never reports");
    assert!(s.simulation_run.as_ref().unwrap().mesh.is_none(), "no mesh of the fine settings");

    // A solve can be stopped too, and a new run works afterwards.
    snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: coarse });
    mesh(&mut engine, st);
    snap(&mut engine, st, ClientRequest::RunSimulation);
    let s = snap(&mut engine, st, ClientRequest::CancelSimulation { tab_id: st });
    assert_eq!(status(&s), SimulationStatus::Cancelled);
    assert_eq!(s.simulation_run.as_ref().unwrap().results.as_ref(), Some(&first));
    wait_workers_stopped(&engine, 10);
    let again = solve(&mut engine, st);
    // A fresh mesh of the same settings (the mesher is not bit-for-bit repeatable).
    assert!((again.max_displacement_mm / first.max_displacement_mm - 1.0).abs() < 1e-3, "{} vs {}", again.max_displacement_mm, first.max_displacement_mm);
}

fn readiness(s: &DocumentSnapshot) -> (bool, bool) {
    let run = s.simulation_run.as_ref().expect("simulation tab");
    (run.mesh_up_to_date, run.contacts_up_to_date)
}

/// The snapshot carries the node's own "mesh up to date" / "contacts up to date" flags
/// (the exact checks Run uses). Meshes and detections are runtime state: after reopening the
/// document both flags are stale and Run is refused until Detect contacts and Mesh again.
#[test]
fn readiness_flags_come_from_the_node_and_are_stale_after_reopen() {
    let mut engine = ServerEngine::default();
    let (st, _) = two_block_study(&mut engine);
    assert_eq!(readiness(&snap(&mut engine, st, ClientRequest::GetSnapshot)), (false, false));
    let s = snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    assert_eq!(readiness(&s), (false, true));
    let s = mesh(&mut engine, st);
    assert_eq!(readiness(&s), (true, true));
    // A mesh-settings edit drops the mesh: the flag follows at once.
    let s = snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: SimMeshSettings { element_size_mm: Some(6.0), quadratic: true, refinements: vec![] } });
    assert_eq!(readiness(&s), (false, true));
    mesh(&mut engine, st);
    solve(&mut engine, st);

    // Reopen the same document in a fresh engine.
    let state = engine.to_document_state();
    let mut reopened = ServerEngine::default();
    reopened.load_document_state(&state);
    let s = snap(&mut reopened, st, ClientRequest::SelectTab { tab_id: st });
    assert_eq!(s.simulation.as_ref().map(|d| d.contacts.len()), Some(1), "the detected contacts are saved");
    assert_eq!(readiness(&s), (false, false), "mesh and detection are runtime state");
    assert!(expect_error(&mut reopened, st, ClientRequest::RunSimulation).contains("Detect contacts"));
    let s = snap(&mut reopened, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    assert_eq!(readiness(&s), (false, true));
    assert!(expect_error(&mut reopened, st, ClientRequest::RunSimulation).contains("Mesh the study first"));
    let s = mesh(&mut reopened, st);
    assert_eq!(readiness(&s), (true, true));
    assert_eq!(solve(&mut reopened, st).bodies.len(), 2);

    // One body: contacts never block.
    let mut single = ServerEngine::default();
    let (_part, st1, _body) = cantilever_study(&mut single);
    assert_eq!(readiness(&snap(&mut single, st1, ClientRequest::GetSnapshot)), (false, true));
}
