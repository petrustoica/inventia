//! A mate on a hole follows the hole when a sketch dimension moves it. The anchor keeps
//! the hole's persistent id, even when the hole moves past another hole of the same
//! size that is now closer to the old position (no geometric guess).

use inventia_kernel::refresh_sketch_loops;
use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec2, DVec3, DatumPlane, DimensionKind, MateFrame, SketchConstraint, SketchCurve, StudioVariable};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FeatureNode, PartBody, ServerResponse, SketchData,
    SketchPlaneRef, SketchSegment, StudioTabId,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn req(engine: &mut ServerEngine, tab: StudioTabId, r: ClientRequest) -> DocumentSnapshot {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, r, 1).0 {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

fn rectangle(id: u64, w: f64, h: f64) -> SketchData {
    let mut sk = SketchData::new(id, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(-w / 2.0, -h / 2.0), DVec2::new(w / 2.0, -h / 2.0), DVec2::new(w / 2.0, h / 2.0), DVec2::new(-w / 2.0, h / 2.0)];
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

fn extrude(id: u64, sketch_id: u64, depth_mm: f64, symmetric: bool, mode: ExtrudeMode) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric,
        mode,
        target_parts: Vec::new(),
        merge_all: mode == ExtrudeMode::Remove,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

/// Holes: A (curve 1) at x = -50 + #hx, B (curve 2) fixed at x = -10, both R5. Point 0 is the
/// fixed dimension origin at (-50, 0).
fn holes(id: u64, hx: f64) -> SketchData {
    let mut sk = SketchData::new(id, "Holes".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(-50.0, 0.0), DVec2::new(-50.0 + hx, 0.0), DVec2::new(-10.0, 0.0)];
    sk.curves = vec![SketchCurve::Circle { id: 1, center_idx: 1, radius_mm: 5.0 }, SketchCurve::Circle { id: 2, center_idx: 2, radius_mm: 5.0 }];
    sk.next_curve_id_counter = 3;
    sk.constraints = vec![
        SketchConstraint::FixPoint { pt_idx: 0, target_uv: DVec2::new(-50.0, 0.0) },
        SketchConstraint::FixPoint { pt_idx: 2, target_uv: DVec2::new(-10.0, 0.0) },
        SketchConstraint::Horizontal { p0: 0, p1: 1 },
        SketchConstraint::Dimension {
            id: 10,
            kind: DimensionKind::Horizontal { p0: 0, p1: 1 },
            value_mm: hx,
            label_pos_uv: DVec2::new(-40.0, 10.0),
            driven: false,
            tolerance: None,
            expression: Some("#hx".into()),
        },
    ];
    refresh_sketch_loops(&mut sk);
    sk
}

fn pin(id: u64) -> SketchData {
    let mut sk = SketchData::new(id, "Pin".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(0.0, 80.0)];
    sk.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 }];
    sk.next_curve_id_counter = 2;
    refresh_sketch_loops(&mut sk);
    sk
}

fn set_hx(engine: &mut ServerEngine, hx: f64) -> DocumentSnapshot {
    let variables = vec![StudioVariable { name: "hx".into(), expression: format!("{hx}"), value_mm: hx, is_angle: false, configurable: false }];
    req(engine, PART_TAB, ClientRequest::UpsertVariables { variables })
}

fn instance(id: u64, part_id: u32, t: [f64; 3], grounded: bool) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: format!("I{id}"),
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

/// The circle center (z = 10) the cylinder face / rim of a hole of the plate is on, by x.
fn has_hole_at(plate: &PartBody, x: f64) -> bool {
    plate.mesh.edges.iter().any(|e| {
        inventia_protocol::mate_anchor::circular_edge_frame_and_signature(plate, e.edge_id, e.local_edge_index)
            .is_some_and(|(f, _)| (DVec3::from_array(f.origin_local_mm) - DVec3::new(x, 0.0, 10.0)).length() < 1e-3)
    })
}

#[test]
fn a_mate_on_a_moved_hole_follows_it_by_id() {
    let mut engine = ServerEngine::default();
    set_hx(&mut engine, 20.0);
    let ids: Vec<u64> = (0..6).map(|_| engine.alloc_id()).collect();
    for feature in [
        FeatureNode::Sketch(rectangle(ids[0], 100.0, 50.0)),
        extrude(ids[1], ids[0], 10.0, false, ExtrudeMode::New),
        FeatureNode::Sketch(holes(ids[2], 20.0)),
        extrude(ids[3], ids[2], 30.0, true, ExtrudeMode::Remove),
        FeatureNode::Sketch(pin(ids[4])),
        extrude(ids[5], ids[4], 30.0, false, ExtrudeMode::New),
    ] {
        let s = req(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let s = req(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    assert_eq!(s.parts.len(), 2, "plate + pin");
    let plate = s.parts.iter().max_by(|a, b| a.mesh.faces.len().cmp(&b.mesh.faces.len())).unwrap().clone();
    let pin_part = s.parts.iter().find(|p| p.part_id != plate.part_id).unwrap().clone();
    assert!(has_hole_at(&plate, -30.0) && has_hole_at(&plate, -10.0), "holes at -30 and -10");

    req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(101, plate.part_id, [0.0; 3], true) });
    req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(102, pin_part.part_id, [100.0, 0.0, 0.0], false) });
    let mate = AssemblyMateSpec {
        id: 0,
        name: "Pin in hole A".into(),
        kind: AssemblyMateKind::Fastened,
        instance_a: 101,
        connector_a: MateFrame::new([-30.0, 0.0, 10.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        instance_b: 102,
        connector_b: MateFrame::new([0.0, 80.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ..Default::default()
    };
    let s = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate });
    let before = s.assembly_mates[0].clone();
    let anchor_before = before.anchor_a.clone().expect("the hole side is anchored");
    assert!(before.status.is_none(), "{:?}", before.status);
    let pin_before = DVec3::from_array(s.assembly_instances.iter().find(|i| i.instance_id == 102).unwrap().translation_mm);

    // Dimension change: hole A moves from x = -30 to x = +30, past hole B (x = -10), which is
    // now much closer to A's old position than A itself.
    let s = set_hx(&mut engine, 80.0);
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let plate_after = s.parts.iter().find(|p| p.part_id == plate.part_id).unwrap().clone();
    assert!(has_hole_at(&plate_after, 30.0) && has_hole_at(&plate_after, -10.0), "hole A moved to +30");

    let s = req(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    let after = s.assembly_mates.iter().find(|m| m.id == before.id).unwrap();
    assert!(after.status.is_none(), "mate is not dangling: {:?}", after.status);
    let anchor_after = after.anchor_a.as_ref().unwrap();
    assert_eq!(
        (anchor_after.kind, anchor_after.face_id, anchor_after.edge_id, anchor_after.local_edge_index),
        (anchor_before.kind, anchor_before.face_id, anchor_before.edge_id, anchor_before.local_edge_index),
        "the mate still references hole A"
    );
    assert!((DVec3::from_array(after.connector_a.origin_local_mm) - DVec3::new(30.0, 0.0, 10.0)).length() < 1e-3, "{:?}", after.connector_a);
    let pin_after = DVec3::from_array(s.assembly_instances.iter().find(|i| i.instance_id == 102).unwrap().translation_mm);
    assert!((pin_after - pin_before - DVec3::new(60.0, 0.0, 0.0)).length() < 1e-3, "pin follows hole A: {pin_before} -> {pin_after}");
}
