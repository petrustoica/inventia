//! Topology optimisation of a Part Studio Simulation study through the public
//! `ServerEngine` API. It is refused like `RunSimulation` until the study is meshed, runs on the
//! simulation worker thread with per-iteration progress, matches a direct `inventia-fea` run,
//! leaves the final design's results `Done` with its density field, and a plain run drops the
//! density field again.

use std::time::{Duration, Instant};

use inventia_fea::{
    Body, FaceRef, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, SurfaceMesh, TopologySettings,
    mesh_body, optimize_topology,
};
use inventia_kernel::refresh_sketch_loops;
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureNode, PartBody, ServerResponse, SimBody,
    SimBodyRef, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind, SimMaterial, SimMeshSettings,
    SimulationSource, SimulationStatus, SketchData, SketchPlaneRef, SketchSegment, StudioTabId, StudioTabKind,
};
use inventia_server::{ServerEngine, TopologyStudy};

const PART_TAB: StudioTabId = 1;
const ELEMENT_MM: f64 = 2.5;

fn snap(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> DocumentSnapshot {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

fn status(s: &DocumentSnapshot) -> SimulationStatus {
    s.simulation_run.as_ref().expect("simulation tab").status.clone()
}

/// Waits for the tab's worker; returns every `Running` stage seen.
fn wait(engine: &mut ServerEngine, tab: StudioTabId) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut stages = Vec::new();
    while engine.simulation_running(tab) {
        assert!(Instant::now() < deadline, "simulation timed out");
        if engine.poll_simulations()
            && let SimulationStatus::Running { stage, .. } = status(&snap(engine, tab, ClientRequest::GetSnapshot))
        {
            stages.push(stage);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    engine.poll_simulations();
    stages
}

/// Rectangle `0..60` x `-10..10` on the Top plane.
fn rect(id: u64) -> SketchData {
    let mut sk = SketchData::new(id, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(0.0, -10.0), DVec2::new(60.0, -10.0), DVec2::new(60.0, 10.0), DVec2::new(0.0, 10.0)];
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

fn extrude(id: u64, sketch_id: u64) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: "Plate".into(),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 4.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: false,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

/// Planar face of `part` whose outward normal is `n`, through `origin . n == d`.
fn plane_face(part: &PartBody, n: [f64; 3], d: f64) -> FaceId {
    part.mesh
        .faces
        .iter()
        .find(|f| {
            matches!(f.kind, FaceSurfaceKind::Plane { origin, normal }
                if (normal.x - n[0]).abs() < 1e-6 && (normal.y - n[1]).abs() < 1e-6 && (normal.z - n[2]).abs() < 1e-6
                    && (origin.x * n[0] + origin.y * n[1] + origin.z * n[2] - d).abs() < 1e-6)
        })
        .map(|f| f.face_id)
        .expect("plane face")
}

/// The node's conversion of a part: kernel tessellation, face id of a triangle's first vertex.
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

#[test]
fn part_studio_cantilever_is_optimised_off_thread() {
    let mut engine = ServerEngine::default();
    let (sk, ex) = (engine.alloc_id(), engine.alloc_id());
    snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(rect(sk)) });
    let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(ex, sk) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let part = s.parts[0].clone();
    let (wall, tip, top) = (plane_face(&part, [-1.0, 0.0, 0.0], 0.0), plane_face(&part, [1.0, 0.0, 0.0], 60.0), plane_face(&part, [0.0, 0.0, 1.0], 4.0));
    let body = SimBodyRef::Part { part_id: part.part_id };

    let s = snap(&mut engine, PART_TAB, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation });
    let st = s.active_tab_id;
    snap(&mut engine, st, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    snap(&mut engine, st, ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(SimMaterial::steel()) } });
    snap(&mut engine, st, ClientRequest::SetSimulationMesh { mesh: SimMeshSettings { element_size_mm: Some(ELEMENT_MM), quadratic: false, refinements: vec![] } });
    let fixture = SimFixture { id: 0, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body, face_id: wall }] };
    snap(&mut engine, st, ClientRequest::UpsertSimulationFixture { fixture });
    let load = SimLoad {
        id: 0,
        name: "Tip".into(),
        kind: SimLoadKind::Force { faces: vec![SimFaceRef { body, face_id: tip }], direction: SimForceDirection::Vector { dir: [0.0, -1.0, 0.0] }, magnitude_n: 100.0 },
    };
    snap(&mut engine, st, ClientRequest::UpsertSimulationLoad { load });

    let study = |volume_fraction: f64| TopologyStudy { design_body: body, keep_out_faces: vec![SimFaceRef { body, face_id: top }], volume_fraction, max_iterations: None };

    // Refused like RunSimulation until meshed; a body outside the study is refused too.
    let e = engine.optimize_simulation_topology(st, study(0.4)).unwrap_err();
    assert!(e.contains("Mesh the study first"), "{e}");
    assert!(!engine.simulation_running(st));
    snap(&mut engine, st, ClientRequest::MeshSimulation { tab_id: st });
    wait(&mut engine, st);
    assert_eq!(status(&snap(&mut engine, st, ClientRequest::GetSnapshot)), SimulationStatus::Meshed);
    let other = TopologyStudy { design_body: SimBodyRef::Part { part_id: part.part_id + 100 }, ..study(0.4) };
    assert!(engine.optimize_simulation_topology(st, other).unwrap_err().contains("not in the study"));

    // An invalid volume fraction fails on the worker with the solver's message.
    engine.optimize_simulation_topology(st, study(1.5)).unwrap();
    wait(&mut engine, st);
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert!(matches!(status(&s), SimulationStatus::Error { message } if message.contains("volume fraction")), "{:?}", status(&s));

    // The optimisation: Running with per-iteration progress, then Done with the density field.
    engine.optimize_simulation_topology(st, study(0.4)).unwrap();
    assert!(engine.simulation_running(st), "runs on a worker thread");
    let stages = wait(&mut engine, st);
    assert!(stages.iter().any(|s| s.starts_with("Optimising: iteration")), "{stages:?}");
    let s = snap(&mut engine, st, ClientRequest::GetSnapshot);
    assert_eq!(status(&s), SimulationStatus::Done);
    let results = s.simulation_run.as_ref().unwrap().results.clone().expect("results of the final design");
    let field = engine.simulation_density_field(st).expect("density field").clone();
    assert_eq!(field.body, body);
    assert!(field.converged);
    assert_eq!(field.node_density.len(), field.node_positions_mm.len());
    assert_eq!(field.node_positions_mm, results.bodies[0].node_positions_mm, "same nodes as the results");
    assert_eq!(field.surface_triangles, results.bodies[0].surface_triangles);
    assert!(field.node_density.iter().chain(&field.element_density).all(|d| (0.0..=1.0).contains(d)));
    assert!((field.volume_fraction - 0.4).abs() < 0.01, "{}", field.volume_fraction);
    let c = &field.compliance_history_nmm;
    assert!(c.windows(2).all(|w| w[1] < w[0]), "compliance keeps decreasing: {c:?}");

    // The same optimisation run directly with inventia-fea.
    let mesh = mesh_body(&surface(&part), &MeshSettings { element_size_mm: Some(ELEMENT_MM), quadratic: false, refinements: vec![] }).unwrap();
    let m = SimMaterial::steel();
    let model = StaticModel {
        bodies: vec![Body {
            mesh,
            material: Material { youngs_modulus_mpa: m.youngs_modulus_mpa, poisson_ratio: m.poisson_ratio, density_t_mm3: m.density_t_mm3(), yield_strength_mpa: m.yield_strength_mpa },
        }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: wall as u64 }] }],
        loads: vec![Load::Force { faces: vec![FaceRef { body: 0, face_id: tip as u64 }], direction: ForceDirection::Vector([0.0, -1.0, 0.0]), magnitude_n: 100.0 }],
        contacts: vec![],
        contact_tolerance_mm: 0.01,
    };
    let direct = optimize_topology(&model, &TopologySettings { keep_faces: vec![top as u64], ..TopologySettings::new(0, 0.4) }).unwrap();
    assert_eq!(direct.history.len(), c.len());
    let (a, b) = (direct.history.last().unwrap().compliance_nmm, c[c.len() - 1]);
    assert!((a - b).abs() < 1e-6 * a, "node {b} vs inventia-fea {a}");
    assert!((results.max_displacement_mm - direct.analysis.max_displacement_mm).abs() < 1e-5 * direct.analysis.max_displacement_mm);

    // A plain run replaces the results and drops the density field.
    snap(&mut engine, st, ClientRequest::RunSimulation);
    wait(&mut engine, st);
    assert_eq!(status(&snap(&mut engine, st, ClientRequest::GetSnapshot)), SimulationStatus::Done);
    assert!(engine.simulation_density_field(st).is_none());
}
