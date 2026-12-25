//! Simulation studies run on a worker thread (`inventia-fea` on the kernel's face-tagged
//! tessellation): results in the snapshot match a direct `inventia-fea` run, progress is
//! reported, invalid / under-constrained studies end in an error, results go stale when the
//! geometry changes, and an assembly study uses the contacts detected before the run.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use inventia_fea::{Body, FaceRef, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, SurfaceMesh, mesh_body, solve_static};
use inventia_kernel::refresh_sketch_loops;
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureNode, PartBody,
    ServerResponse, SimBody, SimBodyRef, SimContactKind, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad,
    SimLoadKind, SimMaterial, SimMeshSettings, SimulationSource, SimulationStatus, SketchData, SketchPlaneRef, SketchSegment,
    StudioTabId, StudioTabKind,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;
const ELEMENT_MM: f64 = 2.5;
const FORCE_N: f64 = 100.0;

fn snap(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> DocumentSnapshot {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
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

/// Planar face of `part` with outward normal `n` at coordinate `x` (along X).
fn x_face(part: &PartBody, nx: f64, x: f64) -> FaceId {
    part.mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { origin, normal } if (normal.x - nx).abs() < 1e-6 && (origin.x - x).abs() < 1e-6))
        .map(|f| f.face_id)
        .expect("x face")
}

fn run_to_end(engine: &mut ServerEngine, tab: StudioTabId) -> DocumentSnapshot {
    // The study is meshed first (Run no longer meshes by itself).
    for req in [ClientRequest::MeshSimulation { tab_id: tab }, ClientRequest::RunSimulation] {
        let s = snap(engine, tab, req);
        let deadline = Instant::now() + Duration::from_secs(300);
        if matches!(s.simulation_run.as_ref().unwrap().status, SimulationStatus::Running { .. }) {
            assert!(engine.simulation_running(tab), "the run is on a worker thread");
            while engine.simulation_running(tab) {
                assert!(Instant::now() < deadline, "simulation timed out");
                engine.poll_simulations();
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    snap(engine, tab, ClientRequest::GetSnapshot)
}

fn status(s: &DocumentSnapshot) -> SimulationStatus {
    s.simulation_run.as_ref().expect("simulation tab").status.clone()
}

/// The same conversion the node makes: kernel tessellation, face id of a triangle's first vertex.
fn surface(part: &PartBody) -> SurfaceMesh {
    let m = &part.mesh;
    let triangles: Vec<[u32; 3]> = m.indices.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
    SurfaceMesh {
        positions: m.positions_mm.iter().map(|p| [p[0] as f64, p[1] as f64, p[2] as f64]).collect(),
        face_ids: triangles.iter().map(|t| m.vertex_face_ids[t[0] as usize] as u64).collect(),
        triangles,
        face_surfaces: Default::default(),
    }
}

fn steel() -> Material {
    let m = SimMaterial::steel();
    Material { youngs_modulus_mpa: m.youngs_modulus_mpa, poisson_ratio: m.poisson_ratio, density_t_mm3: m.density_t_mm3(), yield_strength_mpa: m.yield_strength_mpa }
}

fn tip_load(faces: Vec<SimFaceRef>) -> SimLoad {
    SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force { faces, direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: FORCE_N },
    }
}

fn mesh_settings() -> SimMeshSettings {
    SimMeshSettings { element_size_mm: Some(ELEMENT_MM), quadratic: true, refinements: vec![] }
}

#[test]
fn part_studio_cantilever_runs_off_thread_and_goes_stale() {
    let mut engine = ServerEngine::default();
    let notified = Arc::new(AtomicUsize::new(0));
    let n = notified.clone();
    engine.sim_notify = Some(Arc::new(move || {
        n.fetch_add(1, Ordering::SeqCst);
    }));
    let (sk, ex) = (engine.alloc_id(), engine.alloc_id());
    snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(rect(sk, 0.0, 100.0)) });
    let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(ex, sk, 10.0) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let part = s.parts[0].clone();
    let (wall, tip) = (x_face(&part, -1.0, 0.0), x_face(&part, 1.0, 100.0));
    let body = SimBodyRef::Part { part_id: part.part_id };

    let s = snap(&mut engine, PART_TAB, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    let st = s.active_tab_id;
    snap(&mut engine, st, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    // No study material: the body follows its part's material; steel is set below.
    snap(&mut engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: None } });
    snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: mesh_settings() });
    let fixture = SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body, face_id: wall }] };
    let s = snap(&mut engine, st, ClientRequest::UpsertSimulationFixture { fixture });
    let mut fixture = s.simulation.as_ref().unwrap().fixtures[0].clone();
    snap(&mut engine, st, ClientRequest::UpsertSimulationLoad { load: tip_load(vec![SimFaceRef { body, face_id: tip }]) });

    // Valid study: Running right after the request, Done after the worker finished.
    snap(&mut engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } });
    let s = run_to_end(&mut engine, st);
    assert_eq!(status(&s), SimulationStatus::Done);
    assert!(notified.load(Ordering::SeqCst) >= 4, "progress (meshing, solving, results) and the result were signalled");
    let results = s.simulation_run.as_ref().unwrap().results.clone().expect("results");
    assert_eq!(results.bodies.len(), 1);
    let b = &results.bodies[0];
    assert!(b.is_consistent() && b.body == body && !b.surface_triangles.is_empty());
    assert!(b.surface_triangle_face_ids.contains(&wall) && b.surface_triangle_face_ids.contains(&tip), "faces carried to the display triangles");

    // The same model solved directly with inventia-fea.
    let mesh = mesh_body(&surface(&part), &MeshSettings { element_size_mm: Some(ELEMENT_MM), quadratic: true, refinements: vec![] }).unwrap();
    let model = StaticModel {
        bodies: vec![Body { mesh, material: steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: wall as u64 }] }],
        loads: vec![Load::Force { faces: vec![FaceRef { body: 0, face_id: tip as u64 }], direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: FORCE_N }],
        contacts: vec![],
        contact_tolerance_mm: 0.01,
    };
    let direct = solve_static(&model).unwrap();
    let rel = (results.max_displacement_mm - direct.max_displacement_mm).abs() / direct.max_displacement_mm;
    assert!(rel < 1e-5, "node {} vs inventia-fea {}", results.max_displacement_mm, direct.max_displacement_mm);
    // And close to beam theory (F L^3 / 3 E I, plus a little shear).
    let beam = FORCE_N * 100f64.powi(3) / (3.0 * 210_000.0 * 10.0 * 10f64.powi(3) / 12.0);
    assert!((results.max_displacement_mm / beam - 1.0).abs() < 0.1, "{} vs beam {beam}", results.max_displacement_mm);

    // Geometry change: the results stay but are stale.
    let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(ex, sk, 12.0) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert_eq!(status(&s), SimulationStatus::Stale);
    assert!(s.simulation_run.as_ref().unwrap().results.is_some(), "old results kept");

    // Under-constrained (a roller only stops motion along X): the worker reports it.
    fixture.kind = SimFixtureKind::Roller;
    snap(&mut engine, st, ClientRequest::UpsertSimulationFixture { fixture });
    let s = run_to_end(&mut engine, st);
    assert!(matches!(status(&s), SimulationStatus::Error { message } if message.contains("under-constrained")), "{:?}", status(&s));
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

#[test]
fn assembly_study_detects_and_uses_contacts() {
    let mut engine = ServerEngine::default();
    let ids: Vec<u64> = (0..4).map(|_| engine.alloc_id()).collect();
    for feature in [FeatureNode::Sketch(rect(ids[0], 0.0, 50.0)), extrude(ids[1], ids[0], 10.0), FeatureNode::Sketch(rect(ids[2], 50.0, 100.0)), extrude(ids[3], ids[2], 10.0)] {
        let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let s = snap(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    assert_eq!(s.parts.len(), 2, "two touching blocks");
    let find = |x0: f64| s.parts.iter().find(|p| p.mesh.bounds.is_some_and(|b| (b.min.x as f64 - x0).abs() < 1e-3)).unwrap().clone();
    let (pa, pb) = (find(0.0), find(50.0));
    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(101, pa.part_id, true) });
    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(102, pb.part_id, false) });
    let (a, b) = (SimBodyRef::Instance { instance_id: 101 }, SimBodyRef::Instance { instance_id: 102 });

    let s = snap(&mut engine, ASSY_TAB, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    let st = s.active_tab_id;
    snap(&mut engine, st, ClientRequest::SetSimulationSource { source: SimulationSource::Assembly { tab_id: ASSY_TAB } });
    for body in [a, b] {
        snap(&mut engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } });
    }
    snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: mesh_settings() });
    let wall = SimFaceRef { body: a, face_id: x_face(&pa, -1.0, 0.0) };
    snap(&mut engine, st, ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![wall] } });
    snap(&mut engine, st, ClientRequest::UpsertSimulationLoad { load: tip_load(vec![SimFaceRef { body: b, face_id: x_face(&pb, 1.0, 100.0) }]) });

    // Contacts are detected before the run, not by it.
    snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    let s = run_to_end(&mut engine, st);
    assert_eq!(status(&s), SimulationStatus::Done, "{:?}", status(&s));
    let study = s.simulation.clone().unwrap();
    let (fa, fb) = (x_face(&pa, 1.0, 50.0), x_face(&pb, -1.0, 50.0));
    let touching = |c: &inventia_protocol::SimContact| {
        let sides = [c.faces_a.as_slice(), c.faces_b.as_slice()];
        sides.contains(&[SimFaceRef { body: a, face_id: fa }].as_slice()) && sides.contains(&[SimFaceRef { body: b, face_id: fb }].as_slice())
    };
    let contact = study.contacts.iter().find(|c| touching(c)).expect("the touching faces were detected").clone();
    assert!(contact.auto_detected && contact.kind == SimContactKind::Bonded && contact.id != 0);
    assert_eq!(study.contacts.len(), 1, "{:?}", study.contacts);
    // Two bonded halves bend like the 100 mm cantilever.
    let r = s.simulation_run.as_ref().unwrap().results.clone().unwrap();
    assert_eq!(r.bodies.len(), 2);
    let beam = FORCE_N * 100f64.powi(3) / (3.0 * 210_000.0 * 10.0 * 10f64.powi(3) / 12.0);
    assert!((r.max_displacement_mm / beam - 1.0).abs() < 0.1, "{} vs beam {beam}", r.max_displacement_mm);

    // A user-changed kind survives re-detection.
    let mut changed = contact.clone();
    changed.kind = SimContactKind::NoSeparation;
    snap(&mut engine, st, ClientRequest::UpsertSimulationContact { contact: changed });
    snap(&mut engine, st, ClientRequest::DetectSimulationContacts { tab_id: st });
    let s = run_to_end(&mut engine, st);
    let study = s.simulation.clone().unwrap();
    assert_eq!(study.contacts.len(), 1);
    assert_eq!((study.contacts[0].id, study.contacts[0].kind, study.contacts[0].auto_detected), (contact.id, SimContactKind::NoSeparation, true));
    assert!(!matches!(status(&s), SimulationStatus::Running { .. } | SimulationStatus::NotRun));
}
