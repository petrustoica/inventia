//! Tests for the client-driven batch requests (`DeleteItems`, `RenameVariable`).

use inventia_math::{AssemblyMateSpec, StudioVariable};
use inventia_protocol::{AssemblyInstance, ClientRequest, PlaneData, ServerResponse, SketchPlaneRef, StudioTabId, TreeFolder};

use crate::ServerEngine;

const ASSY_TAB: StudioTabId = 2;
const PART_TAB: StudioTabId = 1;

fn req(engine: &mut ServerEngine, tab: StudioTabId, r: ClientRequest) -> (ServerResponse, bool) {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, r, 1)
}

fn instance(id: u64) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: format!("I{id}"),
        source_tab_id: PART_TAB,
        source_part_id: 1,
        translation_mm: [0.0; 3],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: false,
        source_version_tag: None,
        sub: None,
    }
}

fn var(name: &str, expr: &str) -> StudioVariable {
    StudioVariable { name: name.into(), expression: expr.into(), value_mm: 0.0, is_angle: false, configurable: false }
}

#[test]
fn delete_items_is_one_undo_step() {
    let mut engine = ServerEngine::default();
    let ai = engine.tab_index(ASSY_TAB);
    let (a, b, c) = ((1u64 << 32) | 5, (2u64 << 32) | 5, 77);
    engine.tabs[ai].assembly_instances = vec![instance(a), instance(b), instance(c)];
    engine.tabs[ai].assembly_mates =
        vec![AssemblyMateSpec { id: 900, name: "M".into(), instance_a: b, instance_b: c, ..Default::default() }];
    engine.tabs[ai].folders = vec![TreeFolder { id: 50, name: "F".into(), kind: "instance".into(), item_ids: vec![c], collapsed: false }];
    let undo_before = engine.tabs[ai].undo_stack.len();

    let (resp, broadcast) = req(
        &mut engine,
        ASSY_TAB,
        ClientRequest::DeleteItems { instance_ids: vec![a, b], mate_ids: vec![], feature_ids: vec![], folder_ids: vec![50], connector_ids: vec![] },
    );
    assert!(matches!(resp, ServerResponse::Snapshot(_)) && broadcast);
    let tab = &engine.tabs[ai];
    let ids: Vec<u64> = tab.assembly_instances.iter().map(|i| i.instance_id).collect();
    assert_eq!(ids, vec![c], "only the two salted ids sharing low bits are deleted");
    assert!(tab.assembly_mates.is_empty(), "mates of deleted instances go too");
    assert!(tab.folders.is_empty());
    assert_eq!(tab.undo_stack.len(), undo_before + 1, "exactly one undo step");

    assert!(engine.tabs[ai].undo());
    assert_eq!(engine.tabs[ai].assembly_instances.len(), 3, "one undo restores everything");
    assert_eq!(engine.tabs[ai].folders.len(), 1);
}

#[test]
fn rename_variable_rewrites_expressions_in_one_step() {
    let mut engine = ServerEngine::default();
    let pi = engine.tab_index(PART_TAB);
    engine.tabs[pi].variables = vec![var("len", "10mm"), var("double", "#len*2"), var("len_b", "3mm")];
    let plane = PlaneData {
        id: 11,
        name: "Plane 1".into(),
        base: SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
        offset_mm: 10.0,
        tilt_u_deg: 0.0,
        tilt_v_deg: 0.0,
        frame: SketchPlaneRef::Datum(inventia_math::DatumPlane::Top).frame(),
        visible: true,
        mode: Default::default(),
        offset_expr: Some("#len + #len_b".into()),
        display_size_mm: None,
    };
    engine.tabs[pi].features = vec![inventia_protocol::FeatureNode::Plane(plane)];
    let undo_before = engine.tabs[pi].undo_stack.len();

    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::RenameVariable { old_name: "len".into(), new_name: "size".into() });
    assert!(matches!(resp, ServerResponse::Snapshot(_)), "{resp:?}");
    let tab = &engine.tabs[pi];
    assert_eq!(tab.variables[0].name, "size");
    assert_eq!(tab.variables[1].expression, "#size*2");
    let inventia_protocol::FeatureNode::Plane(p) = &tab.features[0] else { panic!() };
    assert_eq!(p.offset_expr.as_deref(), Some("#size + #len_b"));
    assert_eq!(tab.undo_stack.len(), undo_before + 1);

    // Collisions and unknown names are refused without mutating.
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::RenameVariable { old_name: "size".into(), new_name: "len_b".into() });
    assert!(matches!(resp, ServerResponse::Error { .. }));
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::RenameVariable { old_name: "nope".into(), new_name: "x".into() });
    assert!(matches!(resp, ServerResponse::Error { .. }));
    assert_eq!(engine.tabs[pi].undo_stack.len(), undo_before + 1);
}

// ---- Part Studio state (rebuild errors, previews, mate references) -------------------------

fn snap_of(resp: &ServerResponse) -> &inventia_protocol::DocumentSnapshot {
    match resp {
        ServerResponse::Snapshot(s) => s,
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

fn extrude(id: u64, sketch_id: u64, depth_mm: f64) -> inventia_protocol::ExtrudeData {
    inventia_protocol::ExtrudeData {
        id,
        name: format!("Extrude #{id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric: false,
        mode: inventia_protocol::ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    }
}

/// Part Studio with a 20 x 20 rectangle sketch extruded `depth_mm` (sent through
/// `UpsertSketch` / `UpsertFeature`). Returns (sketch id, extrude id).
fn block(engine: &mut ServerEngine, depth_mm: f64) -> (u64, u64) {
    use inventia_math::{DVec2, DatumPlane, SketchCurve};
    use inventia_protocol::{FeatureNode, SketchData, SketchSegment};
    let mut sk = SketchData::new(0, "Base".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(-10.0, -10.0), DVec2::new(10.0, -10.0), DVec2::new(10.0, 10.0), DVec2::new(-10.0, 10.0)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk.curves = sk
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    let (resp, _) = req(engine, PART_TAB, ClientRequest::UpsertSketch { sketch: sk });
    let sketch_id = snap_of(&resp).features.iter().find(|f| matches!(f, FeatureNode::Sketch(_))).expect("sketch").id();
    let (resp, _) = req(engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(extrude(0, sketch_id, depth_mm)) });
    let snap = snap_of(&resp);
    assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
    assert_eq!(snap.parts.len(), 1);
    let ext_id = snap.features.iter().find(|f| matches!(f, FeatureNode::Extrude(_))).expect("extrude").id();
    (sketch_id, ext_id)
}

fn max_z(snap: &inventia_protocol::DocumentSnapshot) -> f32 {
    snap.parts[0].mesh.bounds.expect("bounds").max.z
}

/// A failing LATER feature never freezes earlier ones. Editing the extrude below a
/// broken chamfer updates the parts at once, and the chamfer failure stays reported in
/// `last_error` (it is not hidden by the otherwise successful rebuild).
#[test]
fn earlier_edit_rebuilds_while_a_later_feature_fails() {
    use inventia_protocol::{ChamferData, ChamferMode, EdgeRef, FeatureNode};
    let mut engine = ServerEngine::default();
    let (_sketch_id, ext_id) = block(&mut engine, 10.0);
    let pi = engine.tab_index(PART_TAB);
    let part = engine.tabs[pi].parts[0].clone();
    let top = part
        .mesh
        .edges
        .iter()
        .find(|e| e.points_mm.len() >= 2 && e.points_mm.iter().all(|p| (p[2] - 10.0).abs() < 1e-3))
        .expect("top edge")
        .clone();
    let (a, b) = (top.points_mm[0], *top.points_mm.last().unwrap());
    let chamfer = FeatureNode::Chamfer(ChamferData {
        id: 0,
        name: "Bad Chamfer".into(),
        edges: vec![EdgeRef {
            part_id: part.part_id,
            edge_id: top.edge_id,
            local_edge_index: top.local_edge_index,
            midpoint_mm: [0.5 * (a[0] + b[0]) as f64, 0.5 * (a[1] + b[1]) as f64, 0.5 * (a[2] + b[2]) as f64],
            pin: Default::default(),
        }],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 500.0,
        dist2_mm: 500.0,
        flip_direction: false,
    });
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: chamfer });
    let snap = snap_of(&resp);
    assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("Bad Chamfer")), "{:?}", snap.last_error);
    assert_eq!(snap.parts.len(), 1, "the block before the failing chamfer still builds");
    assert!((max_z(snap) - 10.0).abs() < 1e-3);

    // Edit the earlier extrude: new depth shows up immediately, the error is still reported.
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(extrude(ext_id, _sketch_id, 25.0)) });
    let snap = snap_of(&resp);
    assert_eq!(snap.parts.len(), 1);
    assert!((max_z(snap) - 25.0).abs() < 1e-3, "earlier edit must apply despite the later failure, got {}", max_z(snap));
    assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("Bad Chamfer")), "{:?}", snap.last_error);

    // Rolling back above the chamfer clears the error; rolling forward reports it again with the
    // same (edited) geometry.
    let chamfer_id = snap.features.last().expect("chamfer").id();
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetRollback { before_feature_id: Some(chamfer_id) });
    let snap = snap_of(&resp);
    assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
    assert!((max_z(snap) - 25.0).abs() < 1e-3);
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetRollback { before_feature_id: None });
    let snap = snap_of(&resp);
    assert!(snap.last_error.is_some());
    assert!((max_z(snap) - 25.0).abs() < 1e-3);
}

/// A manual Part Studio mate reference stays in `snapshot.mate_references` with its own
/// `visible` flag across rebuilds (following its face), apart from the kernel's implicit
/// per-part connectors.
#[test]
fn manual_mate_reference_keeps_visibility_across_rebuilds() {
    use inventia_math::MateFrame;
    use inventia_protocol::{FeatureNode, MateReferenceDef};
    let mut engine = ServerEngine::default();
    let (sketch_id, ext_id) = block(&mut engine, 10.0);
    let pi = engine.tab_index(PART_TAB);
    let part_id = engine.tabs[pi].parts[0].part_id;

    let mc = MateReferenceDef::new(0, "Top".into(), part_id, MateFrame::new([0.0, 0.0, 10.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]));
    let (resp, bc) = req(&mut engine, PART_TAB, ClientRequest::UpsertMateReference { connector: mc });
    assert!(bc);
    let snap = snap_of(&resp);
    assert_eq!(snap.mate_references.len(), 1, "{:?}", snap.mate_references);
    let mut mc = snap.mate_references[0].clone();
    assert_ne!(mc.id, 0);
    assert!(mc.visible);
    assert!(mc.anchor.is_some(), "manual connector attached to the picked face");

    // Hide it.
    mc.visible = false;
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertMateReference { connector: mc.clone() });
    let snap = snap_of(&resp);
    assert_eq!(snap.mate_references.len(), 1);
    assert!(!snap.mate_references[0].visible);

    // Rebuild (deeper extrude): the hidden manual connector survives, still hidden, on the new top.
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(extrude(ext_id, sketch_id, 16.0)) });
    let snap = snap_of(&resp);
    assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
    assert_eq!(snap.mate_references.len(), 1, "only manual connectors live in snapshot.mate_references");
    let after = &snap.mate_references[0];
    assert_eq!(after.id, mc.id);
    assert_eq!(after.name, "Top");
    assert!(!after.visible, "visibility survives the rebuild");
    assert!((after.resolved_frame().origin_local_mm[2] - 16.0).abs() < 1e-3, "{:?}", after.frame);
    // The part carries the same manual connector (same id / visibility) for assemblies.
    let on_part: Vec<&MateReferenceDef> = snap.parts[0].mate_references.iter().filter(|c| c.id == mc.id).collect();
    assert_eq!(on_part.len(), 1);
    assert!(!on_part[0].visible);

    // Show it again.
    let mut shown = after.clone();
    shown.visible = true;
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertMateReference { connector: shown });
    assert!(snap_of(&resp).mate_references[0].visible);
    assert!(snap_of(&resp).parts[0].mate_references.iter().any(|c| c.id == mc.id && c.visible));
}

/// A feature preview never outlives the edit it belongs to. Any request that moves the
/// rollback bar or changes the feature list (here `SetRollback` and `UpsertSketch`) drops it, so
/// `snapshot.preview_mesh` is `None` afterwards.
#[test]
fn rollback_and_sketch_upsert_clear_the_feature_preview() {
    use inventia_protocol::FeatureNode;
    let mut engine = ServerEngine::default();
    let (sketch_id, ext_id) = block(&mut engine, 10.0);
    let preview = |engine: &mut ServerEngine| {
        let feature = FeatureNode::Extrude(extrude(ext_id, sketch_id, 30.0));
        let (resp, _) = req(engine, PART_TAB, ClientRequest::SetPreviewFeature { feature: Some(feature) });
        match resp {
            ServerResponse::PreviewUpdated { preview_mesh, .. } => assert!(preview_mesh.is_some(), "preview is evaluated"),
            other => panic!("expected PreviewUpdated, got {other:?}"),
        }
        let snap = engine.snapshot_for_tab(PART_TAB, 1);
        assert!(snap.preview_mesh.is_some());
    };

    preview(&mut engine);
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetRollback { before_feature_id: Some(ext_id) });
    assert!(snap_of(&resp).preview_mesh.is_none(), "rollback drops the preview");
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetRollback { before_feature_id: None });
    assert!(snap_of(&resp).preview_mesh.is_none(), "the dropped preview does not come back");

    preview(&mut engine);
    let sketch = match engine.snapshot_for_tab(PART_TAB, 1).features.iter().find(|f| f.id() == sketch_id) {
        Some(FeatureNode::Sketch(s)) => s.clone(),
        _ => panic!("sketch"),
    };
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertSketch { sketch });
    let snap = snap_of(&resp);
    assert!(snap.preview_mesh.is_none(), "editing another feature drops the preview");
    assert_eq!(snap.parts.len(), 1);
}

/// Non-finite numbers and zero extrude depths are refused before the engine changes.
#[test]
fn invalid_numbers_are_refused_without_a_mutation() {
    let mut engine = ServerEngine::default();
    let pi = engine.tab_index(PART_TAB);
    let features_before = engine.tabs[pi].features.len();
    let undo_before = engine.tabs[pi].undo_stack.len();
    let history_before = engine.history_log.len();
    let extrude = |depth_mm: f64| ClientRequest::AddExtrude {
        sketch_id: 1,
        selected_regions: vec![],
        selected_faces: vec![],
        depth_mm,
        symmetric: false,
        mode: inventia_protocol::ExtrudeMode::New,
        target_parts: vec![],
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    };
    let plane = |offset_mm: f64| ClientRequest::UpsertPlane {
        plane: PlaneData::new_offset(0, "P".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top), offset_mm),
    };
    for r in [extrude(f64::NAN), extrude(f64::INFINITY), extrude(0.0), plane(f64::NAN), plane(f64::NEG_INFINITY)] {
        let (resp, broadcast) = req(&mut engine, PART_TAB, r);
        match resp {
            ServerResponse::Error { message } => assert!(message.starts_with("invalid request"), "{message}"),
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(!broadcast);
    }
    assert_eq!(engine.tabs[pi].features.len(), features_before);
    assert_eq!(engine.tabs[pi].undo_stack.len(), undo_before, "no undo step");
    assert_eq!(engine.history_log.len(), history_before, "no recorded mutation");

    // A finite plane still works.
    let (resp, _) = req(&mut engine, PART_TAB, plane(5.0));
    assert!(matches!(resp, ServerResponse::Snapshot(_)), "{resp:?}");
}

/// One visibility / color / transparency request on N parts is one undo step and one
/// recorded mutation; one Undo restores all N.
#[test]
fn bulk_part_appearance_is_one_undo_step() {
    use inventia_protocol::FeatureNode;
    let mut engine = ServerEngine::default();
    let (sketch_id, _) = block(&mut engine, 10.0);
    let mut second = extrude(0, sketch_id, 5.0);
    second.offset_mm = 30.0;
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(second) });
    let snap = snap_of(&resp);
    assert_eq!(snap.parts.len(), 2, "{:?}", snap.last_error);
    let ids: Vec<u32> = snap.parts.iter().map(|p| p.part_id).collect();
    let pi = engine.tab_index(PART_TAB);

    let steps = |e: &ServerEngine| (e.tabs[pi].undo_stack.len(), e.history_log.len());
    let check = |e: &ServerEngine, before: (usize, usize), resp: &ServerResponse| {
        match resp {
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                assert_eq!(parts.iter().map(|p| p.part_id).collect::<Vec<_>>(), ids);
            }
            other => panic!("expected PartAppearanceUpdated, got {other:?}"),
        }
        assert_eq!(steps(e), (before.0 + 1, before.1 + 1), "exactly one undo step and one mutation");
    };

    let before = steps(&engine);
    let (resp, broadcast) = req(&mut engine, PART_TAB, ClientRequest::SetPartVisibility { part_ids: ids.clone(), visible: false });
    assert!(broadcast);
    check(&engine, before, &resp);
    assert!(engine.tabs[pi].parts.iter().all(|p| !p.visible));

    let before = steps(&engine);
    let red = [1.0, 0.0, 0.0, 1.0];
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetPartColor { part_ids: ids.clone(), color_rgba: red });
    check(&engine, before, &resp);
    assert!(engine.tabs[pi].parts.iter().all(|p| p.color_rgba == red));

    let before = steps(&engine);
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetPartTransparency { part_ids: ids.clone(), transparent: true });
    check(&engine, before, &resp);
    assert!(engine.tabs[pi].parts.iter().all(|p| p.transparent));

    // Undo walks back one bulk change at a time.
    let undo = |e: &mut ServerEngine| snap_of(&req(e, PART_TAB, ClientRequest::Undo).0).parts.clone();
    assert!(undo(&mut engine).iter().all(|p| !p.transparent && p.color_rgba == red && !p.visible));
    assert!(undo(&mut engine).iter().all(|p| p.color_rgba != red && !p.visible));
    assert!(undo(&mut engine).iter().all(|p| p.visible), "one Undo shows every part again");

    // An empty selection is refused (no step).
    let before = steps(&engine);
    let (resp, _) = req(&mut engine, PART_TAB, ClientRequest::SetPartVisibility { part_ids: vec![], visible: false });
    assert!(matches!(resp, ServerResponse::Error { .. }), "{resp:?}");
    assert_eq!(steps(&engine), before);
}
