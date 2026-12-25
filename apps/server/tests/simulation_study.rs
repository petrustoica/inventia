//! Simulation tabs hold a static study (model, bodies + materials, mesh settings,
//! fixtures, loads, contacts), are edited by requests (one undo step each, results go stale),
//! can be run (an invalid study reports why), and round-trip through bincode / JSON and a
//! vault save / load. Results are runtime state, never saved.

use inventia_protocol::cloud::DocumentState;
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DocumentSnapshot, SavedStudioTab, ServerResponse, SimBody, SimBodyRef, SimContact,
    SimContactDetection, SimContactKind, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind,
    SimMaterial, SimMeshRefinement, SimMeshSettings, SimulationDef, SimulationSource, SimulationStatus, StudioTabId,
    StudioTabKind,
};
use inventia_server::ServerEngine;
use inventia_vault::Vault;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn call(engine: &mut ServerEngine, tab: &mut StudioTabId, req: ClientRequest) -> Box<DocumentSnapshot> {
    match engine.handle_client_request(1, tab, req, 1).0 {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

fn expect_error(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> String {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Error { message } => message,
        _ => panic!("expected an error"),
    }
}

fn status(s: &DocumentSnapshot) -> SimulationStatus {
    s.simulation_run.as_ref().expect("simulation tab").status.clone()
}

fn study(s: &DocumentSnapshot) -> SimulationDef {
    s.simulation.clone().expect("simulation tab")
}

#[test]
fn simulation_tab_holds_a_static_study_and_survives_save_and_load() {
    let mut engine = ServerEngine::default();
    engine.load_demo_bracket_in_tab(PART_TAB);
    let mut t = PART_TAB;
    let part_id = call(&mut engine, &mut t, ClientRequest::GetSnapshot).parts[0].part_id;
    let body = SimBodyRef::Part { part_id };
    let face = |face_id| SimFaceRef { body, face_id };

    // A real Simulation tab, made active, empty.
    let s = call(&mut engine, &mut t, ClientRequest::CreateTab { name: "Simulation 1".into(), kind: StudioTabKind::Simulation });
    let sim_tab = s.active_tab_id;
    assert_eq!(s.tabs.iter().find(|x| x.id == sim_tab).map(|x| x.kind), Some(StudioTabKind::Simulation));
    assert!(!s.is_assembly && s.features.is_empty() && s.parts.is_empty() && s.drawing.is_none());
    assert_eq!(study(&s), SimulationDef::default());
    assert_eq!(status(&s), SimulationStatus::NotRun);
    assert!(s.studio_variables_catalog.iter().all(|(id, _)| *id != sim_tab), "not a Part Studio");

    // Running an empty study names the problem instead of solving.
    let s = call(&mut engine, &mut t, ClientRequest::RunSimulation);
    assert!(matches!(status(&s), SimulationStatus::Error { message } if message.contains("No model")));

    // Setup: model, body + material, mesh, fixture, loads, contact settings.
    assert!(
        expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } })
            .contains("model")
    );
    call(&mut engine, &mut t, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: None } });
    let s = call(&mut engine, &mut t, ClientRequest::RunSimulation);
    let SimulationStatus::Error { message } = status(&s) else { panic!("expected an error status") };
    for needle in ["under-constrained", "No loads"] {
        assert!(message.contains(needle), "{needle:?} missing in {message:?}");
    }
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::aluminum_6061()) } });
    let mesh = SimMeshSettings {
        element_size_mm: Some(3.0),
        quadratic: true,
        refinements: vec![SimMeshRefinement { faces: vec![face(2)], element_size_mm: 0.75 }],
    };
    call(&mut engine, &mut t, ClientRequest::SetSimulationMesh { mesh: mesh.clone() });
    let fixed = SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![face(0)] };
    let s = call(&mut engine, &mut t, ClientRequest::UpsertSimulationFixture { fixture: fixed });
    let mut fixed = study(&s).fixtures[0].clone();
    assert_ne!(fixed.id, 0, "id allocated");
    let tip = SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force { faces: vec![face(1)], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 150.0 },
    };
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationLoad { load: tip });
    let press = SimLoad { id: 0, name: "Press".into(), kind: SimLoadKind::Pressure { faces: vec![face(3)], pressure_mpa: 0.2 } };
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationLoad { load: press });
    let s = call(&mut engine, &mut t, ClientRequest::UpsertSimulationLoad { load: SimLoad { id: 0, name: "Gravity".into(), kind: SimLoadKind::standard_gravity() } });
    let gravity_id = study(&s).loads[2].id;
    let detection = SimContactDetection { enabled: false, tolerance_mm: 0.05, default_kind: SimContactKind::NoSeparation };
    call(&mut engine, &mut t, ClientRequest::SetSimulationContactDetection { detection });
    fixed.kind = SimFixtureKind::Roller;
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationFixture { fixture: fixed.clone() });
    let s = call(&mut engine, &mut t, ClientRequest::DeleteSimulationItem { id: gravity_id });
    let d = study(&s);
    assert_eq!(d.source, Some(SimulationSource::PartStudio { tab_id: PART_TAB }));
    assert_eq!(d.bodies, vec![SimBody { body, material: Some(SimMaterial::aluminum_6061()) }]);
    assert_eq!((d.mesh.clone(), d.contact_detection), (mesh, detection));
    assert_eq!(d.fixtures, vec![fixed.clone()], "edited in place");
    assert_eq!(d.loads.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["Tip", "Press"]);
    assert_eq!(d.problems(), Vec::<String>::new(), "ready to run");

    // A valid study reaches the runner, which checks its faces against the geometry (these
    // placeholder face ids do not exist on the part).
    let s = call(&mut engine, &mut t, ClientRequest::RunSimulation);
    assert!(matches!(status(&s), SimulationStatus::Error { message } if message.contains("no longer exists")));

    // Bad requests are refused.
    let not_a_part = SimBody { body: SimBodyRef::Part { part_id: 999_999 }, material: Some(SimMaterial::steel()) };
    assert!(expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationBody { body: not_a_part }).contains("not a body"));
    let instance = SimBody { body: SimBodyRef::Instance { instance_id: 5 }, material: Some(SimMaterial::steel()) };
    expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationBody { body: instance });
    let mut bad_material = SimMaterial::steel();
    bad_material.youngs_modulus_mpa = -1.0;
    expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(bad_material) } });
    let bad_mesh = SimMeshSettings { element_size_mm: Some(0.0), ..Default::default() };
    expect_error(&mut engine, sim_tab, ClientRequest::SetSimulationMesh { mesh: bad_mesh });
    let wrong_kind = SimulationSource::Assembly { tab_id: PART_TAB };
    assert!(expect_error(&mut engine, sim_tab, ClientRequest::SetSimulationSource { source: wrong_kind }).contains("not an Assembly"));
    let as_load = SimLoad { id: fixed.id, name: "X".into(), kind: SimLoadKind::standard_gravity() };
    assert!(expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationLoad { load: as_load }).contains("another kind"));
    expect_error(&mut engine, sim_tab, ClientRequest::DeleteSimulationItem { id: gravity_id });
    assert!(expect_error(&mut engine, PART_TAB, ClientRequest::RunSimulation).contains("not a Simulation"));

    // Undo restores the deleted load.
    let s = call(&mut engine, &mut t, ClientRequest::Undo);
    assert_eq!(study(&s).loads.len(), 3);
    let s = call(&mut engine, &mut t, ClientRequest::Redo);
    assert_eq!(study(&s), d);

    // Saved tab: kind + study; bincode / JSON round trips; vault write / read; reload.
    let state = engine.to_document_state();
    let saved = state.tabs.iter().find(|x| x.id == sim_tab).expect("saved").clone();
    assert_eq!((saved.kind, saved.simulation.as_ref()), (StudioTabKind::Simulation, Some(&d)));
    assert!(saved.features.is_empty() && saved.drawing.is_none());
    assert!(state.tabs.iter().filter(|x| x.id != sim_tab).all(|x| x.simulation.is_none()));
    let bin: SavedStudioTab = bincode::deserialize(&bincode::serialize(&saved).unwrap()).unwrap();
    assert_eq!((bin.kind, bin.simulation), (StudioTabKind::Simulation, Some(d.clone())));
    let json: DocumentState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(json.tabs.iter().find(|x| x.id == sim_tab).and_then(|x| x.simulation.clone()), Some(d.clone()));
    let snap_bin: DocumentSnapshot = bincode::deserialize(&bincode::serialize(&*s).unwrap()).unwrap();
    assert_eq!((snap_bin.simulation, snap_bin.simulation_run), (s.simulation.clone(), s.simulation_run.clone()));
    let vault = Vault::open_in_memory().expect("vault");
    let back = vault.read_tree(&vault.write_state(&state).expect("write")).expect("read");
    let vt = back.tabs.iter().find(|x| x.id == sim_tab).expect("tab in vault");
    assert_eq!((vt.kind, vt.simulation.clone()), (StudioTabKind::Simulation, Some(d.clone())));

    let mut reloaded = ServerEngine::default();
    reloaded.load_document_state(&back);
    let mut rt = sim_tab;
    let s = call(&mut reloaded, &mut rt, ClientRequest::SelectTab { tab_id: sim_tab });
    assert_eq!(s.simulation, Some(d));
    assert_eq!(status(&s), SimulationStatus::NotRun, "results are never saved");
    let kinds: Vec<StudioTabKind> = s.tabs.iter().map(|x| x.kind).collect();
    assert_eq!(kinds, vec![StudioTabKind::PartStudio, StudioTabKind::Assembly, StudioTabKind::Simulation]);
    // New ids do not collide with the loaded study's items.
    let s = call(&mut reloaded, &mut rt, ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: 0, ..fixed.clone() } });
    let ids: Vec<u64> = study(&s).fixtures.iter().map(|f| f.id).collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn assembly_study_uses_instances_and_switching_the_model_clears_its_references() {
    let mut engine = ServerEngine::default();
    engine.load_demo_bracket_in_tab(PART_TAB);
    let mut t = PART_TAB;
    let part_id = call(&mut engine, &mut t, ClientRequest::GetSnapshot).parts[0].part_id;
    let instance = |id: u64, x: f64| AssemblyInstance {
        instance_id: id,
        name: format!("I{id}"),
        source_tab_id: PART_TAB,
        source_part_id: part_id,
        translation_mm: [x, 0.0, 0.0],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: id == 1001,
        source_version_tag: None,
        sub: None,
    };
    let mut at = ASSY_TAB;
    call(&mut engine, &mut at, ClientRequest::SelectTab { tab_id: ASSY_TAB });
    call(&mut engine, &mut at, ClientRequest::UpsertAssemblyInstance { instance: instance(1001, 0.0) });
    call(&mut engine, &mut at, ClientRequest::UpsertAssemblyInstance { instance: instance(1002, 50.0) });

    let s = call(&mut engine, &mut t, ClientRequest::CreateTab { name: "Simulation 1".into(), kind: StudioTabKind::Simulation });
    let sim_tab = s.active_tab_id;
    call(&mut engine, &mut t, ClientRequest::SetSimulationSource { source: SimulationSource::Assembly { tab_id: ASSY_TAB } });
    let (a, b) = (SimBodyRef::Instance { instance_id: 1001 }, SimBodyRef::Instance { instance_id: 1002 });
    for body in [a, b] {
        call(&mut engine, &mut t, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } });
    }
    let part_body = SimBody { body: SimBodyRef::Part { part_id }, material: Some(SimMaterial::steel()) };
    assert!(expect_error(&mut engine, sim_tab, ClientRequest::UpsertSimulationBody { body: part_body }).contains("not a body"));
    let contact = SimContact {
        id: 0,
        kind: SimContactKind::NoSeparation,
        faces_a: vec![SimFaceRef { body: a, face_id: 4 }],
        faces_b: vec![SimFaceRef { body: b, face_id: 5 }],
        auto_detected: false,
    };
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationContact { contact });
    let fixture = SimFixture {
        id: 0,
        name: "Hinge".into(),
        kind: SimFixtureKind::Pinned,
        faces: vec![SimFaceRef { body: a, face_id: 7 }],
    };
    call(&mut engine, &mut t, ClientRequest::UpsertSimulationFixture { fixture });
    let s = call(&mut engine, &mut t, ClientRequest::DeleteSimulationBody { body: b });
    let d = study(&s);
    assert_eq!(d.bodies.len(), 1);
    assert_eq!(d.contacts.len(), 1, "kept: the study reports the dangling contact");
    assert!(d.problems().iter().any(|p| p.contains("not in the study")));

    // A different model invalidates every body / face reference.
    let s = call(&mut engine, &mut t, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    let d = study(&s);
    assert!(d.bodies.is_empty() && d.fixtures.is_empty() && d.loads.is_empty() && d.contacts.is_empty());
    assert_eq!(d.source, Some(SimulationSource::PartStudio { tab_id: PART_TAB }));
}
