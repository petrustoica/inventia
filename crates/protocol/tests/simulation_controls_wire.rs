//! Wire contract of the simulation controls (stop / mesh / detect contacts) and part
//! materials: every new request and runtime payload survives the framed bincode codec.

use inventia_protocol::cloud::DocumentState;
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, PartBody, PartMaterial, SavedStudioTab, SimBody, SimBodyMesh,
    SimBodyRef, SimMaterial, SimMeshPreview, SimulationResults, SimulationRun, SimulationStatus, StudioTabKind, read_frame,
    write_frame,
};

/// Encodes `msg` with the framed codec and decodes it again.
fn through_frame<T: serde::Serialize + serde::de::DeserializeOwned>(msg: &T) -> T {
    let mut buf = Vec::new();
    write_frame(&mut buf, msg).expect("encode");
    read_frame(&mut buf.as_slice()).expect("decode")
}

#[test]
fn cancel_simulation_and_cancelled_status_round_trip() {
    match through_frame(&ClientRequest::CancelSimulation { tab_id: 7 }) {
        ClientRequest::CancelSimulation { tab_id } => assert_eq!(tab_id, 7),
        other => panic!("decoded as {other:?}"),
    }

    // A cancelled run keeps the previous results.
    let previous = SimulationResults { node_count: 12, element_count: 3, max_von_mises_mpa: 42.0, ..Default::default() };
    let run = SimulationRun { status: SimulationStatus::Cancelled, results: Some(previous), ..Default::default() };
    assert_eq!(through_frame(&run), run);

    let snap = DocumentSnapshot { simulation_run: Some(run.clone()), ..Default::default() };
    assert_eq!(through_frame(&snap).simulation_run, Some(run));
}

#[test]
fn mesh_simulation_and_mesh_preview_round_trip() {
    match through_frame(&ClientRequest::MeshSimulation { tab_id: 3 }) {
        ClientRequest::MeshSimulation { tab_id } => assert_eq!(tab_id, 3),
        other => panic!("decoded as {other:?}"),
    }

    let tet = SimBodyMesh {
        body: SimBodyRef::Part { part_id: 4 },
        node_positions_mm: vec![[0.0; 3], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 10.0]],
        display_triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]],
        element_edges: vec![[0, 1], [0, 2], [0, 3], [1, 2], [1, 3], [2, 3]],
        element_count: 1,
        node_count: 4,
    };
    assert!(tet.is_consistent());
    let mut broken = tet.clone();
    broken.element_edges.push([0, 4]);
    assert!(!broken.is_consistent(), "edge index out of range");

    let other = SimBodyMesh { body: SimBodyRef::Instance { instance_id: 9 }, element_count: 2, node_count: 0, ..tet.clone() };
    let preview = SimMeshPreview { bodies: vec![tet, other], mesh_ms: 3.5 };
    assert_eq!((preview.node_count(), preview.element_count()), (4, 3));

    let run = SimulationRun { status: SimulationStatus::Meshed, results: None, mesh: Some(preview), ..Default::default() };
    assert_eq!(through_frame(&run), run);
    let snap = DocumentSnapshot { simulation_run: Some(run.clone()), ..Default::default() };
    assert_eq!(through_frame(&snap).simulation_run, Some(run));
}

#[test]
fn detect_simulation_contacts_round_trips() {
    match through_frame(&ClientRequest::DetectSimulationContacts { tab_id: 11 }) {
        ClientRequest::DetectSimulationContacts { tab_id } => assert_eq!(tab_id, 11),
        other => panic!("decoded as {other:?}"),
    }
}

#[test]
fn material_library_holds_the_common_materials_and_all_are_valid() {
    let lib = PartMaterial::library();
    let names: Vec<&str> = lib.iter().map(|m| m.name.as_str()).collect();
    for wanted in [
        "Aluminum 6061", "Aluminum 7075", "Steel S235", "Steel S355", "Steel 1045", "Stainless Steel 304",
        "Stainless Steel 316", "Titanium Ti-6Al-4V", "Brass C360", "Copper C110", "ABS", "PLA", "PETG", "Nylon PA6",
        "POM (Acetal)", "Polycarbonate",
    ] {
        assert!(names.contains(&wanted), "{wanted} missing from {names:?}");
    }
    let mut unique = names.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), names.len(), "names are unique");
    for m in &lib {
        assert_eq!(m.problem(), None, "{m:?}");
        assert_eq!(PartMaterial::library_material(&m.name).as_ref(), Some(m));
    }
    assert_eq!(lib[0], PartMaterial::aluminum_6061(), "library order");
    assert_eq!(PartMaterial::aluminum_6061().name, "Aluminum 6061");
    assert_eq!(PartMaterial::aluminum_6061().density_g_cm3, 2.70);
    assert_eq!(PartMaterial::library_material("Unobtainium"), None);

    let mut bad = PartMaterial::steel();
    bad.ultimate_strength_mpa = bad.yield_strength_mpa - 1.0;
    assert!(bad.problem().unwrap().contains("ultimate"));
    bad = PartMaterial { density_g_cm3: 0.0, ..PartMaterial::abs() };
    assert!(bad.problem().unwrap().contains("density"));
}

#[test]
fn part_material_travels_on_parts_requests_saved_tabs_and_studies() {
    let custom = PartMaterial { name: "Custom Aluminum 6061".into(), density_g_cm3: 2.9, ..PartMaterial::aluminum_6061() };

    match through_frame(&ClientRequest::SetPartMaterial { part_ids: vec![1, 4], material: Some(custom.clone()) }) {
        ClientRequest::SetPartMaterial { part_ids, material } => assert_eq!((part_ids, material), (vec![1, 4], Some(custom.clone()))),
        other => panic!("decoded as {other:?}"),
    }

    let part = PartBody {
        part_id: 4,
        name: "Bracket".into(),
        color_rgba: [1.0; 4],
        visible: true,
        mesh: Default::default(),
        material: Some(custom.clone()),
        mass_props: Default::default(),
        transparent: false,
        mate_references: Vec::new(),
        info: Default::default(),
    };
    let snap = DocumentSnapshot { parts: vec![part.clone()], ..Default::default() };
    assert_eq!(through_frame(&snap).parts, vec![part]);

    // Saved tabs (persisted as JSON in the vault) carry the per-part materials.
    let tab = SavedStudioTab {
        id: 1,
        name: "Part Studio 1".into(),
        kind: StudioTabKind::PartStudio,
        drawing: None,
        simulation: None,
        features: Vec::new(),
        part_visibility: Vec::new(),
        part_colors: Vec::new(),
        part_materials: vec![(4, custom.clone()), (2, PartMaterial::steel())],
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
    let json: SavedStudioTab = serde_json::from_str(&serde_json::to_string(&tab).unwrap()).unwrap();
    assert_eq!(json.part_materials, tab.part_materials);
    let mut state = DocumentState { tabs: vec![tab], ..Default::default() };
    state.canonicalize();
    assert_eq!(state.tabs[0].part_materials.iter().map(|p| p.0).collect::<Vec<_>>(), vec![2, 4], "sorted by part id");

    // A study body takes the part's material as is (one shared type).
    let body = SimBody { body: SimBodyRef::Part { part_id: 4 }, material: snap.parts[0].material.clone() };
    let sim: SimMaterial = custom;
    assert_eq!(body.material, Some(sim));
}
