//! Server-level tests: anchored (geometry-associative) mates and DragAssemblyInstances.

use inventia_math::assembly_solver::MateAnchorKind;
use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec2, DatumPlane, MateFrame};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, ExtrudeData, ExtrudeMode, FeatureId, FeatureNode, ServerResponse, SketchData,
    SketchPlaneRef, SketchSegment, StudioTabId,
};
use inventia_kernel::refresh_sketch_loops;

use crate::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

struct PlateIds {
    plate_extrude: FeatureId,
    hole_extrude: FeatureId,
}

/// Part Studio: 100 x 50 plate of thickness `t`, through hole r = 5 at (30, 20) cut by a
/// separate Remove extrude.
fn build_plate(engine: &mut ServerEngine, t: f64) -> PlateIds {
    let (s1, e1, s2, e2) = (engine.alloc_id(), engine.alloc_id(), engine.alloc_id(), engine.alloc_id());
    let mut sk1 = SketchData::new(s1, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk1.points = vec![DVec2::new(0.0, 0.0), DVec2::new(100.0, 0.0), DVec2::new(100.0, 50.0), DVec2::new(0.0, 50.0)];
    sk1.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk1.curves = sk1
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| inventia_math::SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    refresh_sketch_loops(&mut sk1);
    let mut sk2 = SketchData::new(s2, "Hole".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk2.points = vec![DVec2::new(30.0, 20.0)];
    sk2.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 }];
    refresh_sketch_loops(&mut sk2);
    let ext = |id, name: &str, sketch_id, depth_mm, mode| {
        FeatureNode::Extrude(ExtrudeData {
            id,
            name: name.into(),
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
    };
    let idx = engine.tab_index(PART_TAB);
    let tab = &mut engine.tabs[idx];
    tab.features = vec![
        FeatureNode::Sketch(sk1),
        ext(e1, "Plate Extrude", s1, t, ExtrudeMode::New),
        FeatureNode::Sketch(sk2),
        ext(e2, "Hole Cut", s2, 200.0, ExtrudeMode::Remove),
    ];
    engine.rebuild_tab(PART_TAB);
    assert!(engine.tabs[idx].last_error.is_none(), "{:?}", engine.tabs[idx].last_error);
    assert_eq!(engine.tabs[idx].parts.len(), 1);
    PlateIds { plate_extrude: e1, hole_extrude: e2 }
}

fn set_plate_thickness(engine: &mut ServerEngine, ids: &PlateIds, t: f64) {
    let idx = engine.tab_index(PART_TAB);
    for f in &mut engine.tabs[idx].features {
        if let FeatureNode::Extrude(e) = f
            && e.id == ids.plate_extrude
        {
            e.depth_mm = t;
        }
    }
    engine.rebuild_tab(PART_TAB);
}

fn instance(id: u64, part_id: u32, t: [f64; 3], grounded: bool) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: format!("Plate <{id}>"),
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

fn req(engine: &mut ServerEngine, tab: StudioTabId, r: ClientRequest) -> (ServerResponse, bool) {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, r, 1)
}

/// Two plates, B stacked on A, revolute through the hole (A top hole edge <-> B bottom hole
/// edge). Returns the assembly tab index.
fn setup(engine: &mut ServerEngine, a_grounded: bool) -> (PlateIds, usize) {
    let ids = build_plate(engine, 5.0);
    let part_id = engine.tabs[engine.tab_index(PART_TAB)].parts[0].part_id;
    let ai = engine.tab_index(ASSY_TAB);
    engine.tabs[ai].assembly_instances = vec![instance(101, part_id, [0.0; 3], a_grounded), instance(102, part_id, [0.0, 0.0, 5.0], false)];
    let mate = AssemblyMateSpec {
        id: 0,
        name: "Hinge".into(),
        kind: AssemblyMateKind::Revolute,
        instance_a: 101,
        connector_a: MateFrame::new([30.0, 20.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        instance_b: 102,
        connector_b: MateFrame::new([30.0, 20.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ..Default::default()
    };
    let (resp, bc) = req(engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate });
    assert!(bc, "{resp:?}");
    (ids, ai)
}

#[test]
fn anchored_mate_follows_dimension_change_and_dangles_when_hole_is_deleted() {
    let mut engine = ServerEngine::default();
    let (ids, ai) = setup(&mut engine, true);
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert_ne!(mate.id, 0);
    let aa = mate.anchor_a.clone().expect("anchor a inferred");
    let ab = mate.anchor_b.clone().expect("anchor b inferred");
    assert_eq!(aa.kind, MateAnchorKind::CircularEdgeCenter, "{aa:?}");
    assert_eq!(ab.kind, MateAnchorKind::CircularEdgeCenter, "{ab:?}");
    assert!(mate.status.is_none(), "{:?}", mate.status);
    assert!((engine.tabs[ai].assembly_instances[1].translation_mm[2] - 5.0).abs() < 1e-6);

    // Thicken the plate: A's top hole edge moves to z = 12, B re-solves on top of it.
    set_plate_thickness(&mut engine, &ids, 12.0);
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert!((mate.connector_a.origin_local_mm[2] - 12.0).abs() < 1e-3, "{:?}", mate.connector_a);
    assert!((mate.connector_a.origin_local_mm[0] - 30.0).abs() < 1e-3);
    assert!(mate.connector_b.origin_local_mm[2].abs() < 1e-3, "{:?}", mate.connector_b);
    let b = &engine.tabs[ai].assembly_instances[1];
    assert!((b.translation_mm[2] - 12.0).abs() < 1e-3, "{:?}", b.translation_mm);
    assert!(b.translation_mm[0].abs() < 1e-3 && b.translation_mm[1].abs() < 1e-3);
    assert!(mate.status.is_none());

    // Delete the hole feature: the anchored edges are gone -> dangling, last frames kept, no
    // instance motion, no panic.
    let before = engine.tabs[ai].assembly_instances.clone();
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::DeleteFeature { feature_id: ids.hole_extrude });
    assert!(matches!(resp, ServerResponse::Snapshot(_)), "{resp:?}");
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert!(mate.is_dangling(), "{:?}", mate.status);
    assert!((mate.connector_a.origin_local_mm[2] - 12.0).abs() < 1e-3);
    assert_eq!(engine.tabs[ai].assembly_instances, before);

    // Undo brings the hole back: the mate heals.
    let (_, _) = req(&mut engine, PART_TAB, ClientRequest::Undo);
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert!(!mate.is_dangling(), "{:?}", mate.status);
}

/// A client that moves the parts itself sends where all of them stand. When the mates hold there,
/// that is taken digit for digit, or its parts would jump back to what the server makes of it.
#[test]
fn poses_that_fit_are_taken_as_they_are() {
    let mut engine = ServerEngine::default();
    let (_ids, ai) = setup(&mut engine, false);
    let mut both = engine.tabs[ai].assembly_instances.clone();
    let turn = 17.3_f64;
    let (s, c) = turn.to_radians().sin_cos();
    for i in &mut both {
        let [x, y, z] = i.translation_mm;
        i.translation_mm = [c * x - s * y + 41.7, s * x + c * y - 3.1, z + 0.123_456_789];
        i.rotation_deg[2] += turn;
    }
    req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: both.clone(), dragged_ids: vec![102], commit: false });
    assert_eq!(engine.tabs[ai].assembly_instances, both);
    req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: both.clone(), dragged_ids: vec![102], commit: true });
    assert_eq!(engine.tabs[ai].assembly_instances, both);
    // One part alone, torn off its hinge: the mates decide.
    let mut torn = both[1].clone();
    torn.translation_mm[2] += 60.0;
    req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: vec![torn], dragged_ids: vec![102], commit: true });
    assert!(engine.tabs[ai].assembly_mates.iter().all(|m| m.status.is_none()), "{:?}", engine.tabs[ai].assembly_mates);
}

#[test]
fn drag_assembly_instances_commit_semantics() {
    let mut engine = ServerEngine::default();
    let (_ids, ai) = setup(&mut engine, false);
    let undo_len = engine.tabs[ai].undo_stack.len();
    let history_len = engine.history_log.len();
    let a0 = engine.tabs[ai].assembly_instances[0].clone();
    let b0 = engine.tabs[ai].assembly_instances[1].clone();

    // Spin B about the hinge axis (through (30, 20)) in several transient steps.
    let mut last = b0.clone();
    for step in 1..=5 {
        let ang = (step as f64) * 15.0;
        let r = ang.to_radians();
        // Rotation about z through (30, 20): t = c - R c
        let (c, s) = (r.cos(), r.sin());
        let t = [30.0 - (c * 30.0 - s * 20.0), 20.0 - (s * 30.0 + c * 20.0), b0.translation_mm[2]];
        let mut b = b0.clone();
        b.translation_mm = t;
        b.rotation_deg = [0.0, 0.0, ang];
        let (resp, broadcast) =
            req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: vec![b.clone()], dragged_ids: vec![102], commit: false });
        // [wire] Transient frames answer with a tiny poses delta, never a snapshot.
        match &resp {
            ServerResponse::InstancePosesUpdated { tab_id, poses, .. } => {
                assert_eq!(*tab_id, ASSY_TAB);
                let p = poses.iter().find(|p| p.0 == 102).expect("dragged instance pose");
                assert!((p.2[2] - ang).abs() < 1e-6, "{p:?}");
                // Only instances whose pose changed (bitwise; the solver may touch the partner
                // at 1e-12 level) plus the requested ones.
                assert!(poses.len() <= engine.tabs[ai].assembly_instances.len());
                assert!(bincode::serialize(&resp).unwrap().len() < 256);
            }
            other => panic!("expected InstancePosesUpdated, got {other:?}"),
        }
        assert!(broadcast, "transient drag must broadcast");
        assert_eq!(engine.tabs[ai].undo_stack.len(), undo_len, "no undo step while dragging");
        assert_eq!(engine.history_log.len(), history_len, "no history commit while dragging");
        let a = &engine.tabs[ai].assembly_instances[0];
        for k in 0..3 {
            assert!((a.translation_mm[k] - a0.translation_mm[k]).abs() < 1e-6, "ungrounded partner must not jitter");
            assert!((a.rotation_deg[k] - a0.rotation_deg[k]).abs() < 1e-6);
        }
        last = engine.tabs[ai].assembly_instances[1].clone();
        assert!((last.rotation_deg[2] - ang).abs() < 1e-6, "{:?}", last.rotation_deg);
    }

    // Release: exactly one undo step + one history entry.
    let (resp, broadcast) =
        req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: vec![last.clone()], dragged_ids: vec![102], commit: true });
    assert!(broadcast);
    assert!(matches!(resp, ServerResponse::Snapshot(_)), "release answers with a full snapshot");
    assert_eq!(engine.tabs[ai].undo_stack.len(), undo_len + 1);
    assert_eq!(engine.history_log.len(), history_len + 1);

    // Undo returns to the pre-drag pose in one step.
    req(&mut engine, ASSY_TAB, ClientRequest::Undo);
    let b = &engine.tabs[ai].assembly_instances[1];
    for k in 0..3 {
        assert!((b.translation_mm[k] - b0.translation_mm[k]).abs() < 1e-6, "{:?}", b.translation_mm);
        assert!((b.rotation_deg[k] - b0.rotation_deg[k]).abs() < 1e-6);
    }

    // A commit without any change is a no-op (no undo step, no broadcast).
    let n = engine.tabs[ai].undo_stack.len();
    let cur = engine.tabs[ai].assembly_instances[1].clone();
    let (_, broadcast) = req(&mut engine, ASSY_TAB, ClientRequest::DragAssemblyInstances { instances: vec![cur], dragged_ids: vec![102], commit: true });
    assert!(!broadcast);
    assert_eq!(engine.tabs[ai].undo_stack.len(), n);
}

#[test]
fn mate_handler_rejects_bad_references_and_cascades_deletes() {
    let mut engine = ServerEngine::default();
    let (_ids, ai) = setup(&mut engine, true);
    let mate_id = engine.tabs[ai].assembly_mates[0].id;

    // Self-mate and missing instance are rejected without mutating.
    let n = engine.tabs[ai].assembly_mates.len();
    let bad = AssemblyMateSpec { name: "Self".into(), instance_a: 102, instance_b: 102, ..Default::default() };
    let (resp, bc) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: bad });
    assert!(matches!(resp, ServerResponse::Error { .. }) && !bc);
    let bad = AssemblyMateSpec { name: "Ghost".into(), instance_a: 101, instance_b: 999, ..Default::default() };
    let (resp, _) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: bad });
    assert!(matches!(resp, ServerResponse::Error { .. }));
    assert_eq!(engine.tabs[ai].assembly_mates.len(), n);

    // Movement relation on the hinge, then delete the hinge: the relation is removed too.
    let rel = AssemblyMateSpec::new_movement_relation(0, "Gear".into(), mate_id, mate_id, 1, 2.0, false);
    let (resp, _) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: rel });
    assert!(matches!(resp, ServerResponse::Error { .. }), "relation onto the same mate twice is invalid");
    let second = AssemblyMateSpec {
        name: "Planar".into(),
        kind: AssemblyMateKind::Parallel,
        instance_a: 101,
        instance_b: 102,
        ..Default::default()
    };
    req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: second });
    let second_id = engine.tabs[ai].assembly_mates.iter().find(|m| m.name == "Planar").unwrap().id;
    let rel = AssemblyMateSpec::new_movement_relation(0, "Gear".into(), mate_id, second_id, 1, 2.0, false);
    let (_, bc) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: rel });
    assert!(bc);
    assert_eq!(engine.tabs[ai].assembly_mates.len(), 3);
    req(&mut engine, ASSY_TAB, ClientRequest::DeleteAssemblyMate { mate_id });
    assert_eq!(engine.tabs[ai].assembly_mates.len(), 1, "orphan relation removed");

    // Deleting an instance removes its mates (and nothing panics).
    req(&mut engine, ASSY_TAB, ClientRequest::DeleteAssemblyInstance { instance_id: 102 });
    assert!(engine.tabs[ai].assembly_mates.is_empty());
}

#[test]
fn renaming_an_instance_onto_another_name_keeps_names_unique() {
    let mut engine = ServerEngine::default();
    let (_ids, ai) = setup(&mut engine, true);
    let mut b = engine.tabs[ai].assembly_instances[1].clone();
    b.name = engine.tabs[ai].assembly_instances[0].name.clone();
    req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: b });
    let names: Vec<String> = engine.tabs[ai].assembly_instances.iter().map(|i| i.name.clone()).collect();
    assert_ne!(names[0], names[1], "{names:?}");
}

/// A mate to the assembly origin (`instance_a = 0`, the virtual world origin) pulls the
/// instance onto the origin and stays valid (never dangling / invalid) across anchor refreshes
/// and source part rebuilds.
#[test]
fn mate_to_assembly_origin_moves_instance_and_survives_refresh() {
    let mut engine = ServerEngine::default();
    let ids = build_plate(&mut engine, 5.0);
    let part_id = engine.tabs[engine.tab_index(PART_TAB)].parts[0].part_id;
    let ai = engine.tab_index(ASSY_TAB);
    engine.tabs[ai].assembly_instances = vec![instance(201, part_id, [40.0, -15.0, 7.0], false)];
    let mate = AssemblyMateSpec {
        id: 0,
        name: "Origin".into(),
        kind: AssemblyMateKind::Fastened,
        instance_a: 0,
        connector_a: MateFrame::default(),
        instance_b: 201,
        connector_b: MateFrame::default(),
        ..Default::default()
    };
    let (resp, bc) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate });
    assert!(bc, "{resp:?}");
    let ServerResponse::Snapshot(snap) = &resp else { panic!("{resp:?}") };
    assert_eq!(snap.assembly_mates.len(), 1);
    assert_eq!(snap.assembly_mates[0].instance_a, 0);
    assert!(snap.assembly_mates[0].status.is_none(), "{:?}", snap.assembly_mates[0].status);
    let t = snap.assembly_instances[0].translation_mm;
    assert!(t.iter().all(|v| v.abs() < 1e-6), "instance must move onto the origin, got {t:?}");

    // Anchor refresh (with and without legacy upgrade) keeps the origin side untouched and valid.
    engine.refresh_assembly_anchors(ai, None, true);
    engine.refresh_assembly_anchors(ai, None, false);
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert_eq!(mate.instance_a, 0);
    assert_eq!(mate.connector_a, MateFrame::default());
    assert!(mate.anchor_a.is_none(), "the origin side has no geometry anchor");
    assert!(!mate.is_dangling(), "{:?}", mate.status);
    assert!(mate.status.is_none(), "{:?}", mate.status);

    // A source part rebuild re-solves and keeps the origin mate.
    set_plate_thickness(&mut engine, &ids, 9.0);
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert!(mate.status.is_none(), "{:?}", mate.status);
    let t = engine.tabs[ai].assembly_instances[0].translation_mm;
    assert!(t.iter().all(|v| v.abs() < 1e-6), "{t:?}");
    // Full reload path (rebuild_all) as well.
    engine.rebuild_all();
    let mate = engine.tabs[ai].assembly_mates[0].clone();
    assert!(mate.status.is_none(), "{:?}", mate.status);
    assert_eq!(engine.tabs[ai].assembly_mates.len(), 1);
}

/// Replicated instances belong to their Replicate folder. Deleting that folder (one
/// `DeleteItems`) deletes every replica and its generated mate; undo brings them back.
#[test]
fn deleting_the_replicate_folder_deletes_replicas_and_their_mates() {
    let mut engine = ServerEngine::default();
    let (_ids, ai) = setup(&mut engine, true);
    let part_id = engine.tabs[engine.tab_index(PART_TAB)].parts[0].part_id;
    // Two more grounded plates whose holes receive replicas of B.
    engine.tabs[ai].assembly_instances.push(instance(103, part_id, [200.0, 0.0, 0.0], true));
    engine.tabs[ai].assembly_instances.push(instance(104, part_id, [400.0, 0.0, 0.0], true));
    let hole_face = engine.tabs[engine.tab_index(PART_TAB)].parts[0]
        .mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, inventia_protocol::FaceSurfaceKind::Cylinder { radius_mm, .. } if (radius_mm - 5.0).abs() < 1e-3))
        .expect("hole face")
        .face_id;
    let seed_id = engine.tabs[ai].assembly_mates[0].id;
    let instances_before: Vec<u64> = engine.tabs[ai].assembly_instances.iter().map(|i| i.instance_id).collect();

    let (resp, bc) = req(
        &mut engine,
        ASSY_TAB,
        ClientRequest::ReplicateInstance { source_instance_id: 102, seed_mate_id: seed_id, target_faces: vec![(103, hole_face), (104, hole_face)], target_edges: vec![] },
    );
    assert!(bc, "{resp:?}");
    let replies = std::mem::take(&mut engine.pending_replies);
    let created = match replies.first() {
        Some(ServerResponse::ReplicateReport { created_instance_ids, skipped, .. }) => {
            assert!(skipped.is_empty(), "{skipped:?}");
            created_instance_ids.clone()
        }
        other => panic!("expected a ReplicateReport, got {other:?}"),
    };
    assert_eq!(created.len(), 2);
    let tab = &engine.tabs[ai];
    assert_eq!(tab.assembly_instances.len(), instances_before.len() + 2);
    assert_eq!(tab.assembly_mates.len(), 3, "seed + one generated mate per replica");
    let folder = tab.folders.iter().find(|f| f.kind == crate::assembly::REPLICATE_FOLDER_KIND).expect("replicate folder").clone();
    let mut items = folder.item_ids.clone();
    items.sort_unstable();
    let mut want = created.clone();
    want.sort_unstable();
    assert_eq!(items, want, "replicas are children of the replicate folder");
    let undo_len = tab.undo_stack.len();

    let (resp, bc) = req(
        &mut engine,
        ASSY_TAB,
        ClientRequest::DeleteItems { instance_ids: vec![], mate_ids: vec![], feature_ids: vec![], folder_ids: vec![folder.id], connector_ids: vec![] },
    );
    assert!(bc);
    let ServerResponse::Snapshot(snap) = &resp else { panic!("{resp:?}") };
    let ids: Vec<u64> = snap.assembly_instances.iter().map(|i| i.instance_id).collect();
    assert_eq!(ids, instances_before, "every replica is gone, nothing else");
    assert_eq!(snap.assembly_mates.len(), 1, "generated mates are gone, the seed stays");
    assert_eq!(snap.assembly_mates[0].id, seed_id);
    assert!(snap.folders.iter().all(|f| f.id != folder.id));
    assert_eq!(engine.tabs[ai].undo_stack.len(), undo_len + 1, "one undo step");

    // Undo restores the replicas, their mates and the folder; DeleteFolder cascades the same way.
    req(&mut engine, ASSY_TAB, ClientRequest::Undo);
    assert_eq!(engine.tabs[ai].assembly_instances.len(), instances_before.len() + 2);
    assert_eq!(engine.tabs[ai].assembly_mates.len(), 3);
    let (resp, _) = req(&mut engine, ASSY_TAB, ClientRequest::DeleteFolder { folder_id: folder.id });
    let ServerResponse::Snapshot(snap) = &resp else { panic!("{resp:?}") };
    assert_eq!(snap.assembly_instances.len(), instances_before.len());
    assert_eq!(snap.assembly_mates.len(), 1);
}

/// A Simulation tab's snapshot carries its study's model so the study can be set up in the
/// viewport: the source Part Studio's parts (+ bounds), or the source Assembly's instances
/// with their catalog meshes. `is_assembly` stays false.
#[test]
fn simulation_snapshot_carries_the_source_model() {
    use inventia_protocol::{SimulationSource, StudioTabKind};
    let mut engine = ServerEngine::default();
    let _ = setup(&mut engine, true);
    let mut sim_tab = PART_TAB;
    engine.handle_client_request(1, &mut sim_tab, ClientRequest::CreateTab { name: "Study".into(), kind: StudioTabKind::Simulation }, 1);
    assert_ne!(sim_tab, PART_TAB, "CreateTab switches to the new tab");

    // No source yet: nothing to show.
    let s = engine.snapshot_for_tab(sim_tab, 1);
    assert!(s.parts.is_empty() && s.assembly_instances.is_empty());

    // Part Studio source: its parts with meshes and the scene bounds.
    req(&mut engine, sim_tab, ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: PART_TAB } });
    let s = engine.snapshot_for_tab(sim_tab, 1);
    let src = &engine.tabs[engine.tab_index(PART_TAB)];
    assert!(!s.is_assembly && s.simulation.is_some());
    assert_eq!(s.parts.len(), 1);
    assert_eq!(s.parts[0].part_id, src.parts[0].part_id);
    assert!(!s.parts[0].mesh.indices.is_empty(), "the part carries its B-rep mesh");
    assert!(s.scene.bounds.is_some());
    assert!(s.assembly_instances.is_empty());

    // Assembly source: its instances, and the catalog meshes they reference.
    req(&mut engine, sim_tab, ClientRequest::SetSimulationSource { source: SimulationSource::Assembly { tab_id: ASSY_TAB } });
    let s = engine.snapshot_for_tab(sim_tab, 1);
    assert!(!s.is_assembly);
    assert!(s.parts.is_empty());
    let ids: Vec<u64> = s.assembly_instances.iter().map(|i| i.instance_id).collect();
    assert_eq!(ids, vec![101, 102]);
    let part_id = s.assembly_instances[0].source_part_id;
    let entry = s.part_catalog.iter().find(|c| c.tab_id == PART_TAB && c.part.part_id == part_id && c.instance_id.is_none()).unwrap();
    assert!(!entry.part.mesh.indices.is_empty(), "instanced parts carry their mesh");
}

fn mate(name: &str, kind: AssemblyMateKind, a: (u64, [f64; 3]), b: (u64, [f64; 3])) -> ClientRequest {
    let frame = |p| MateFrame::new(p, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let mate = AssemblyMateSpec { name: name.into(), kind, instance_a: a.0, connector_a: frame(a.1), instance_b: b.0, connector_b: frame(b.1), ..Default::default() };
    ClientRequest::UpsertAssemblyMate { mate }
}

/// Four bolts through two plates say the same thing several times, with sizes rounded by
/// people. Four thousandths of a millimetre is together; four tenths is not.
#[test]
fn mates_that_repeat_each_other_may_differ_a_little() {
    let mut engine = ServerEngine::default();
    let (_, ai) = setup(&mut engine, true);
    let second = |off: f64| mate("Second bolt", AssemblyMateKind::Cylindrical, (101, [5.0, 5.0, 5.0]), (102, [5.0 + off, 5.0, 0.0]));
    let (r, _) = req(&mut engine, ASSY_TAB, second(0.4));
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("Hinge") && message.contains("Nothing was changed")), "{r:?}");
    let (r, changed) = req(&mut engine, ASSY_TAB, second(0.004));
    assert!(changed, "{r:?}");
    assert!(engine.tabs[ai].assembly_mates.iter().all(|m| m.status.is_none()), "{:?}", engine.tabs[ai].assembly_mates);
}

/// A mate that cannot hold is not kept, and leaves no undo step.
#[test]
fn a_mate_that_does_not_fit_changes_nothing() {
    let mut engine = ServerEngine::default();
    let (_, ai) = setup(&mut engine, true);
    let state = |e: &ServerEngine| (e.tabs[ai].assembly_instances.clone(), e.tabs[ai].assembly_mates.clone(), e.tabs[ai].undo_stack.len());
    let before = state(&engine);
    // The hinge holds the plates together; this wants them 20 mm apart.
    let (r, changed) = req(&mut engine, ASSY_TAB, mate("Apart", AssemblyMateKind::Fastened, (101, [30.0, 20.0, 25.0]), (102, [30.0, 20.0, 0.0])));
    assert!(matches!(r, ServerResponse::Error { .. }) && !changed);
    assert_eq!(state(&engine), before);
}

/// One mate that does not fit (made by an older version, or by a changed part) does not stop
/// the others.
#[test]
fn an_old_bad_mate_does_not_stop_new_ones() {
    let mut engine = ServerEngine::default();
    let (_, ai) = setup(&mut engine, true);
    let part_id = engine.tabs[ai].assembly_instances[0].source_part_id;
    engine.tabs[ai].assembly_instances.push(instance(103, part_id, [0.0, 80.0, 0.0], false));
    let ClientRequest::UpsertAssemblyMate { mate: mut bad } = mate("Old", AssemblyMateKind::Fastened, (101, [30.0, 20.0, 25.0]), (102, [30.0, 20.0, 0.0])) else { unreachable!() };
    bad.id = 900;
    engine.tabs[ai].assembly_mates.push(bad);
    // As when the document is opened.
    engine.refresh_and_solve_assembly(ai, false);
    let (r, changed) = req(&mut engine, ASSY_TAB, mate("On top", AssemblyMateKind::Fastened, (102, [0.0, 0.0, 5.0]), (103, [0.0; 3])));
    assert!(changed, "{r:?}");
    let tab = &engine.tabs[ai];
    assert_eq!(tab.assembly_mates.iter().filter(|m| m.status.is_some()).map(|m| m.id).collect::<Vec<_>>(), [900]);
    let at = |id| glam::DVec3::from_array(tab.assembly_instances.iter().find(|i| i.instance_id == id).unwrap().translation_mm);
    assert!((at(102).z - 5.0).abs() < 1e-3 && (at(103).z - 10.0).abs() < 1e-3, "{} {}", at(102), at(103));
}

#[test]
fn a_ball_mate_holds_a_point_and_lets_everything_turn() {
    let mut engine = ServerEngine::default();
    let (_, ai) = setup(&mut engine, true);
    let mate_id = engine.tabs[ai].assembly_mates[0].id;
    req(&mut engine, ASSY_TAB, ClientRequest::DeleteAssemblyMate { mate_id });
    engine.tabs[ai].assembly_instances[1].rotation_deg = [20.0, 35.0, 50.0];
    let (r, changed) = req(&mut engine, ASSY_TAB, mate("Ball", AssemblyMateKind::Ball, (101, [1.0, 2.0, 9.0]), (102, [4.0, 5.0, 6.0])));
    assert!(changed, "{r:?}");
    let b = &engine.tabs[ai].assembly_instances[1];
    let [x, y, z] = b.rotation_deg.map(f64::to_radians);
    let p = glam::DVec3::from_array(b.translation_mm) + glam::DQuat::from_euler(glam::EulerRot::XYZ, x, y, z) * glam::DVec3::new(4.0, 5.0, 6.0);
    assert!((p - glam::DVec3::new(1.0, 2.0, 9.0)).length() < 1e-5, "{p}");
    assert!((b.rotation_deg[1] - 35.0).abs() < 40.0 && b.rotation_deg != [0.0; 3], "still turned: {:?}", b.rotation_deg);
}
