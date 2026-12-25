//! Regression tests for the server review: mesh ledger guarantees, writer backpressure,
//! transient drags (reload / disconnect), derived mate status, CreateVersion, Replicate.

use std::sync::Mutex;
use std::sync::mpsc;

use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec2, DatumPlane, MateFrame};
use inventia_protocol::{
    AssemblyInstance, BRepSceneMesh, ClientRequest, ExtrudeData, ExtrudeMode, FaceSurfaceKind, FeatureNode, PartBody,
    ServerResponse, SharedMesh, SketchData, SketchPlaneRef, SketchSegment, StudioTabId,
};
use inventia_kernel::refresh_sketch_loops;

use crate::ServerEngine;
use crate::bench::{BenchClient, start_temp_node, temp_dir};
use crate::mesh_ledger::MeshLedger;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn tri_mesh(seed: f32) -> BRepSceneMesh {
    BRepSceneMesh {
        positions_mm: vec![[seed, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 3],
        vertex_face_ids: vec![1; 3],
        indices: vec![0, 1, 2],
        ..Default::default()
    }
}

fn snap_with(meshes: &[SharedMesh]) -> ServerResponse {
    let parts = meshes
        .iter()
        .enumerate()
        .map(|(i, m)| PartBody {
            part_id: i as u32 + 1,
            name: String::new(),
            color_rgba: [1.0; 4],
            visible: true,
            mesh: m.clone(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: Vec::new(),
            info: Default::default(),
        })
        .collect();
    ServerResponse::Snapshot(Box::new(inventia_protocol::DocumentSnapshot { parts, ..Default::default() }))
}

/// A stubbed mesh can always be served, even when its allocation died right after the stub
/// was written (part rebuilt / removed) and even when the ledger entry pointed at an older,
/// dead allocation of the same content.
#[test]
fn ledger_can_serve_every_stub_it_wrote() {
    let mut ledger = MeshLedger::new();
    let a = SharedMesh::new(tri_mesh(3.0));
    let h = a.content_hash();
    let mut first = snap_with(std::slice::from_ref(&a));
    ledger.prepare(&mut first);
    drop(first);
    drop(a); // the original allocation is gone; the ledger only has a dead Weak.

    // Same content, new allocation (undo / rebuild): stubbed...
    let b = SharedMesh::new(tri_mesh(3.0));
    let mut second = snap_with(std::slice::from_ref(&b));
    ledger.prepare(&mut second);
    let ServerResponse::Snapshot(s) = &second else { unreachable!() };
    assert!(s.parts[0].mesh.is_stub());
    drop(second);
    drop(b); // ...and the part is rebuilt away before the client asks.

    let (found, missing) = ledger.take_requested(&[h]);
    assert!(missing.is_empty(), "a stub the node wrote must stay servable");
    assert_eq!(found[0].content_hash(), h);
    assert!(!found[0].is_stub() && !found[0].positions_mm.is_empty());
}

/// A slow client gets the latest state, not every intermediate frame: queued pose frames of
/// one tab merge per instance (latest wins) and queued snapshots collapse to the newest.
#[test]
fn writer_coalesces_queued_pose_frames_and_snapshots() {
    let (tx, rx) = mpsc::channel();
    let pose = |epoch, id, x: f64| ServerResponse::InstancePosesUpdated { epoch, tab_id: 2, poses: vec![(id, [x, 0.0, 0.0], [0.0; 3])] };
    tx.send(pose(1, 7, 1.0)).unwrap();
    tx.send(pose(2, 8, 2.0)).unwrap();
    tx.send(pose(3, 7, 3.0)).unwrap();
    tx.send(snap_with(&[SharedMesh::new(tri_mesh(1.0))])).unwrap();
    tx.send(snap_with(&[SharedMesh::new(tri_mesh(2.0))])).unwrap();
    drop(tx);
    let mut buf: Vec<u8> = Vec::new();
    crate::node::run_conn_writer(rx, &mut buf, &Mutex::new(MeshLedger::new()));
    let mut cur = std::io::Cursor::new(buf);
    let mut frames: Vec<ServerResponse> = Vec::new();
    while let Ok(f) = inventia_protocol::read_frame(&mut cur) {
        frames.push(f);
    }
    assert_eq!(frames.len(), 2, "{frames:?}");
    match &frames[0] {
        ServerResponse::InstancePosesUpdated { epoch, poses, .. } => {
            assert_eq!(*epoch, 3);
            assert_eq!(poses.len(), 2);
            assert_eq!(poses.iter().find(|p| p.0 == 7).unwrap().1[0], 3.0, "latest pose wins");
        }
        other => panic!("{other:?}"),
    }
    match &frames[1] {
        ServerResponse::Snapshot(s) => assert_eq!(s.parts[0].mesh.positions_mm[0][0], 2.0, "newest snapshot"),
        other => panic!("{other:?}"),
    }
}

fn line_curves(s: &mut SketchData) {
    s.curves = s
        .segments
        .iter()
        .enumerate()
        .map(|(i, seg)| inventia_math::SketchCurve::Line { id: i as u32 + 1, start_idx: seg.start_idx, end_idx: seg.end_idx })
        .collect();
}

fn ext(id: u64, sketch_id: u64, depth_mm: f64, mode: ExtrudeMode) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric: false,
        mode,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

/// Plate 100 x 50 x 5 with holes r=4 at x=20, r=4 at x=50, r=6 at x=80 (y=25), plus a separate
/// pin (r=4, 30 long) at (200, 25). Returns (plate part, pin part).
fn plate_and_pin(e: &mut ServerEngine) -> (u32, u32) {
    let ids: Vec<u64> = (0..6).map(|_| e.alloc_id()).collect();
    let mut plate = SketchData::new(ids[0], "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    plate.points = vec![DVec2::new(0.0, 0.0), DVec2::new(100.0, 0.0), DVec2::new(100.0, 50.0), DVec2::new(0.0, 50.0)];
    plate.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    line_curves(&mut plate);
    refresh_sketch_loops(&mut plate);
    let mut holes = SketchData::new(ids[2], "Holes".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    holes.points = vec![DVec2::new(20.0, 25.0), DVec2::new(50.0, 25.0), DVec2::new(80.0, 25.0)];
    holes.curves = vec![
        inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 4.0 },
        inventia_math::SketchCurve::Circle { id: 2, center_idx: 1, radius_mm: 4.0 },
        inventia_math::SketchCurve::Circle { id: 3, center_idx: 2, radius_mm: 6.0 },
    ];
    refresh_sketch_loops(&mut holes);
    let mut pin = SketchData::new(ids[4], "Pin".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    pin.points = vec![DVec2::new(200.0, 25.0)];
    pin.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 4.0 }];
    refresh_sketch_loops(&mut pin);
    let idx = e.tab_index(PART_TAB);
    e.tabs[idx].features = vec![
        FeatureNode::Sketch(plate),
        ext(ids[1], ids[0], 5.0, ExtrudeMode::New),
        FeatureNode::Sketch(holes),
        ext(ids[3], ids[2], 50.0, ExtrudeMode::Remove),
        FeatureNode::Sketch(pin),
        ext(ids[5], ids[4], 30.0, ExtrudeMode::New),
    ];
    e.rebuild_tab(PART_TAB);
    let parts = &e.tabs[idx].parts;
    assert!(e.tabs[idx].last_error.is_none(), "{:?}", e.tabs[idx].last_error);
    assert_eq!(parts.len(), 2, "plate + pin");
    let plate_id = parts.iter().find(|p| p.mesh.bounds.unwrap().max.x < 150.0).unwrap().part_id;
    let pin_id = parts.iter().find(|p| p.part_id != plate_id).unwrap().part_id;
    (plate_id, pin_id)
}

fn inst(id: u64, name: &str, part_id: u32, t: [f64; 3], grounded: bool) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: name.into(),
        source_tab_id: PART_TAB,
        source_part_id: part_id,
        translation_mm: t,
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded,
        source_version_tag: None,
        sub: None,
    }
}

fn hole_face(e: &ServerEngine, plate_id: u32, x: f64, r: f64) -> u32 {
    let idx = e.tab_index(PART_TAB);
    let p = e.tabs[idx].parts.iter().find(|p| p.part_id == plate_id).unwrap();
    p.mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { axis_origin, radius_mm, .. } if (axis_origin.x - x).abs() < 1e-3 && (radius_mm - r).abs() < 1e-3))
        .map(|f| f.face_id)
        .unwrap_or_else(|| panic!("hole at x={x} r={r}"))
}

/// Pin revolute-mated into hole 1 (seed). Returns the seed mate id.
fn assembly_with_seed(e: &mut ServerEngine, plate_id: u32, pin_id: u32) -> u64 {
    let ai = e.tab_index(ASSY_TAB);
    e.tabs[ai].assembly_instances = vec![inst(501, "Plate", plate_id, [0.0; 3], true), inst(502, "Pin", pin_id, [0.0, 80.0, 0.0], false)];
    let mate = AssemblyMateSpec {
        id: 0,
        name: "Pin in hole".into(),
        kind: AssemblyMateKind::Revolute,
        instance_a: 501,
        connector_a: MateFrame::new([20.0, 25.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        instance_b: 502,
        connector_b: MateFrame::new([200.0, 25.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ..Default::default()
    };
    let mut t = ASSY_TAB;
    let (resp, ok) = e.handle_client_request(1, &mut t, ClientRequest::UpsertAssemblyMate { mate }, 1);
    assert!(ok, "{resp:?}");
    e.tabs[ai].assembly_mates[0].id
}

#[test]
fn replicate_applies_only_to_selected_matching_faces_in_one_step() {
    let mut e = ServerEngine::default();
    let (plate, pin) = plate_and_pin(&mut e);
    let seed = assembly_with_seed(&mut e, plate, pin);
    let ai = e.tab_index(ASSY_TAB);
    let undo_before = e.tabs[ai].undo_stack.len();
    let history_before = e.history_log.len();
    let hole2 = hole_face(&e, plate, 50.0, 4.0);
    let big = hole_face(&e, plate, 80.0, 6.0);
    let top = e.tabs[e.tab_index(PART_TAB)]
        .parts
        .iter()
        .find(|p| p.part_id == plate)
        .unwrap()
        .mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { normal, .. } if normal.z > 0.9))
        .unwrap()
        .face_id;

    let mut t = ASSY_TAB;
    let (resp, changed) = e.handle_client_request(
        1,
        &mut t,
        ClientRequest::ReplicateInstance { source_instance_id: 502, seed_mate_id: seed, target_faces: vec![(501, hole2), (501, big), (501, top), (501, hole2)], target_edges: vec![] },
        1,
    );
    assert!(changed && matches!(resp, ServerResponse::Snapshot(_)), "{resp:?}");
    let report = e.pending_replies.pop().expect("report queued");
    let ServerResponse::ReplicateReport { created_instance_ids, skipped, .. } = report else { panic!("{report:?}") };
    assert_eq!(created_instance_ids.len(), 1, "only the matching selected hole");
    assert_eq!(skipped.len(), 3, "{skipped:?}");
    assert!(skipped.iter().any(|s| s.1 == big && s.2.contains("differs")), "bigger hole rejected: {skipped:?}");
    assert!(skipped.iter().any(|s| s.1 == top), "plane rejected");
    assert!(skipped.iter().any(|s| s.2.contains("duplicate")));

    // One undo step, one mutation, one folder, one new mate of the same kind.
    assert_eq!(e.tabs[ai].undo_stack.len(), undo_before + 1);
    assert_eq!(e.history_log.len(), history_before + 1);
    let new_id = created_instance_ids[0];
    let folder = e.tabs[ai].folders.iter().find(|f| f.item_ids == vec![new_id]).expect("replicate folder");
    assert!(folder.name.starts_with("Replicate"));
    let mate = e.tabs[ai].assembly_mates.iter().find(|m| m.instance_b == new_id).expect("replica mate");
    assert_eq!(mate.kind, AssemblyMateKind::Revolute);
    assert_eq!(mate.instance_a, 501);
    assert!(mate.status.is_none(), "{:?}", mate.status);
    assert!((mate.connector_a.origin_local_mm[0] - 50.0).abs() < 1e-3, "{:?}", mate.connector_a);
    // The new pin sits in hole 2 (its bottom center at (50, 25, 5)).
    let p = e.tabs[ai].assembly_instances.iter().find(|i| i.instance_id == new_id).unwrap();
    let want = [50.0 - 200.0, 0.0, 5.0];
    for k in 0..3 {
        assert!((p.translation_mm[k] - want[k]).abs() < 1e-3, "{:?} vs {want:?}", p.translation_mm);
    }

    // Undo removes everything at once.
    let (_, _) = e.handle_client_request(1, &mut t, ClientRequest::Undo, 1);
    assert!(e.tabs[ai].assembly_instances.iter().all(|i| i.instance_id != new_id));
    assert!(e.tabs[ai].assembly_mates.iter().all(|m| m.instance_b != new_id));
}

#[test]
fn reload_mid_drag_drops_the_stale_drag_base() {
    let mut e = ServerEngine::default();
    let (plate, pin) = plate_and_pin(&mut e);
    assembly_with_seed(&mut e, plate, pin);
    let ai = e.tab_index(ASSY_TAB);
    let mut moved = e.tabs[ai].assembly_instances[1].clone();
    moved.translation_mm[2] += 40.0;
    let mut t = ASSY_TAB;
    e.handle_client_request(1, &mut t, ClientRequest::DragAssemblyInstances { instances: vec![moved], dragged_ids: vec![502], commit: false }, 1);
    assert!(!e.drag_undo_bases.is_empty());
    // A sync pull / merge reloads the document mid-drag.
    let st = e.to_document_state();
    e.load_document_state(&st);
    assert!(e.drag_undo_bases.is_empty(), "the old base would be pushed as a bogus undo step");
}

#[test]
fn finalize_transient_drags_records_exactly_one_step() {
    let mut e = ServerEngine::default();
    let (plate, pin) = plate_and_pin(&mut e);
    assembly_with_seed(&mut e, plate, pin);
    let ai = e.tab_index(ASSY_TAB);
    let undo = e.tabs[ai].undo_stack.len();
    let hist = e.history_log.len();
    let mut t = ASSY_TAB;
    for k in 1..=3 {
        let mut moved = e.tabs[ai].assembly_instances[1].clone();
        moved.translation_mm[2] = 5.0 + k as f64 * 10.0;
        e.handle_client_request(1, &mut t, ClientRequest::DragAssemblyInstances { instances: vec![moved], dragged_ids: vec![502], commit: false }, 1);
    }
    assert_eq!(e.tabs[ai].undo_stack.len(), undo, "transient frames create no undo steps");
    assert!(e.finalize_transient_drags());
    assert_eq!(e.tabs[ai].undo_stack.len(), undo + 1);
    assert_eq!(e.history_log.len(), hist + 1);
    assert!(e.drag_undo_bases.is_empty());
    assert!(!e.finalize_transient_drags(), "idempotent");
}

#[test]
fn mate_status_is_not_persisted() {
    let mut e = ServerEngine::default();
    let ai = e.tab_index(ASSY_TAB);
    e.tabs[ai].assembly_mates.push(AssemblyMateSpec { id: 9, status: Some("Dangling: x".into()), ..Default::default() });
    let st = e.to_document_state();
    let tab = st.tabs.iter().find(|t| t.kind.is_assembly()).unwrap();
    assert!(tab.assembly_mates.iter().all(|m| m.status.is_none()), "derived status must not reach commits / merges");
}

#[test]
fn custom_scripts_load_exactly_and_dedupe_by_uuid() {
    let mk = |uuid: &str, name: &str| inventia_protocol::CustomScriptManifest {
        uuid: uuid.into(),
        name: name.into(),
        description: String::new(),
        author_email: String::new(),
        params: vec![],
        script_py: String::new(),
    };
    let mut st = ServerEngine::initial_document_state();
    assert!(st.custom_scripts.is_empty(), "no built-in scripts");
    st.custom_scripts = vec![mk("a", "A1"), mk("b", "B"), mk("a", "A2")];
    let mut e = ServerEngine::default();
    e.load_document_state(&st);
    assert_eq!(e.custom_scripts.len(), 2);
    assert_eq!(e.custom_scripts.iter().find(|m| m.uuid == "a").unwrap().name, "A2");
    let mut st2 = st.clone();
    st2.canonicalize();
    assert_eq!(st2.custom_scripts.len(), 2);
    // A document without scripts really has none after a reload.
    st.custom_scripts.clear();
    e.load_document_state(&st);
    assert!(e.custom_scripts.is_empty());
}

/// Over TCP: CreateVersion used to self-deadlock (session guard alive across create_version);
/// a client vanishing mid-drag leaves a committed drag, visible to the other client.
#[test]
fn create_version_and_disconnect_mid_drag_over_tcp() {
    let dir = temp_dir("review_tcp");
    let node = start_temp_node(&dir);
    let mut a = BenchClient::connect(node.local_addr);
    let mut b = BenchClient::connect(node.local_addr);
    let doc = a.open_new_document("Review");
    b.open_document(&doc);
    let mut ids = inventia_vault::IdAllocator::new_random();
    for f in crate::demo_bracket_features(&mut ids) {
        a.call(ClientRequest::UpsertFeature { feature: f });
    }
    let rep = a.call(ClientRequest::CreateVersion { name: "V-review".into() });
    assert!(rep.error().is_none(), "{:?}", rep.error());
    assert!(rep.snapshot().is_some(), "CreateVersion answers (no deadlock)");

    let snap = a.call(ClientRequest::GetSnapshot).snapshot().cloned().unwrap();
    let part = snap.parts[0].part_id;
    a.call(ClientRequest::SelectTab { tab_id: ASSY_TAB });
    b.call(ClientRequest::SelectTab { tab_id: ASSY_TAB });
    let rep = a.call(ClientRequest::UpsertAssemblyInstances {
        instances: vec![inst(0, "Base", part, [0.0; 3], true), inst(0, "Moving", part, [100.0, 0.0, 0.0], false)],
        fixed_instance_id: None,
    });
    let assy = rep.snapshot().cloned().unwrap();
    let mut moving = assy.assembly_instances.iter().find(|i| !i.grounded).cloned().unwrap();
    moving.translation_mm = [100.0, 77.0, 0.0];
    a.call(ClientRequest::DragAssemblyInstances { instances: vec![moving.clone()], dragged_ids: vec![moving.instance_id], commit: false });
    drop(a); // vanishes mid-drag
    let ok = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let s = b.call(ClientRequest::GetSnapshot).snapshot().cloned().unwrap();
        s.history_log.iter().any(|h| h.label.contains("completed on disconnect"))
            && s.assembly_instances.iter().any(|i| i.instance_id == moving.instance_id && i.translation_mm[1] == 77.0)
    });
    assert!(ok, "the interrupted drag is committed and visible to the remaining client");
    drop(b);
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ledger_releases_replaced_models() {
    let mut ledger = MeshLedger::new();
    let a = SharedMesh::new(tri_mesh(9.0));
    let mut s1 = snap_with(std::slice::from_ref(&a));
    ledger.prepare(&mut s1);
    let mut s2 = snap_with(std::slice::from_ref(&a)); // stubbed -> held in the ring
    ledger.prepare(&mut s2);
    drop((s1, s2));
    let weak = a.downgrade();
    drop(a);
    assert!(weak.is_alive(), "held while recent");
    for _ in 0..crate::mesh_ledger::RECENT_RESPONSES {
        let mut empty = snap_with(&[]);
        ledger.prepare(&mut empty);
    }
    assert!(!weak.is_alive(), "stub-free snapshots rotate the ring: the old model is released");
}

#[test]
fn old_vault_schema_is_refused_and_left_untouched() {
    let dir = temp_dir("oldvault");
    let path = dir.join("node.sqlite3");
    {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT); PRAGMA user_version = 1;").unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let err = match inventia_vault::Vault::open(&path) {
        Ok(_) => panic!("old schema must be refused"),
        Err(e) => e.to_string(),
    };
    assert!(err.contains("node.sqlite3") && err.contains("version 1"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "never modified");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn instance_upserts_are_labelled_by_what_changed_and_drag_cancel_records_nothing() {
    let mut e = ServerEngine::default();
    let (plate, pin) = plate_and_pin(&mut e);
    assembly_with_seed(&mut e, plate, pin);
    let ai = e.tab_index(ASSY_TAB);
    let mut t = ASSY_TAB;
    let pin_inst = e.tabs[ai].assembly_instances[1].clone();
    let label = |e: &ServerEngine| e.history_log.last().unwrap().label.clone();

    let hidden = AssemblyInstance { visible: false, ..pin_inst.clone() };
    e.handle_client_request(1, &mut t, ClientRequest::UpsertAssemblyInstance { instance: hidden }, 1);
    assert!(label(&e).contains("Hide"), "{}", label(&e));
    let reset = AssemblyInstance { translation_mm: [0.0; 3], rotation_deg: [0.0; 3], visible: false, ..pin_inst.clone() };
    e.handle_client_request(1, &mut t, ClientRequest::UpsertAssemblyInstance { instance: reset }, 1);
    assert!(label(&e).contains("Reset position"), "{}", label(&e));
    let mut new = pin_inst.clone();
    new.instance_id = 0;
    e.handle_client_request(1, &mut t, ClientRequest::UpsertAssemblyInstance { instance: new }, 1);
    assert!(label(&e).contains("Insert"), "{}", label(&e));

    // Drag then cancel (client re-sends the start poses with commit = false): no undo entry,
    // no history entry, and finalizing finds nothing to record.
    let undo = e.tabs[ai].undo_stack.len();
    let hist = e.history_log.len();
    let start = e.tabs[ai].assembly_instances.iter().find(|i| i.instance_id == pin_inst.instance_id).cloned().unwrap();
    let mut moved = start.clone();
    moved.translation_mm[0] += 25.0;
    for inst in [moved, start] {
        e.handle_client_request(1, &mut t, ClientRequest::DragAssemblyInstances { instances: vec![inst], dragged_ids: vec![pin_inst.instance_id], commit: false }, 1);
    }
    assert_eq!(e.tabs[ai].undo_stack.len(), undo);
    assert_eq!(e.history_log.len(), hist);
    assert!(e.pending_mutations.is_empty());
    assert!(!e.finalize_transient_drags(), "a cancelled drag commits nothing");
}
