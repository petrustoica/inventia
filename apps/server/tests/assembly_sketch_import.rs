//! A Part Studio sketch can be imported into an Assembly tab as a positioned display
//! reference (planes cannot), and the placed sketch renders through `build_dynamic_overlay`.

use inventia_math::{DVec2, DVec3, DatumPlane, SketchCurve};
use inventia_protocol::{
    AssemblySketchData, ClientRequest, DocumentSnapshot, FeatureNode, PlaneData, ServerResponse, SketchData,
    SketchPlaneRef, StudioTabId,
};
use inventia_render::{SketchOverlayInput, build_dynamic_overlay};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;
const LINE_ID: u32 = 7;

fn call(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> ServerResponse {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, req, 1).0
}

fn snap(resp: ServerResponse) -> Box<DocumentSnapshot> {
    match resp {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

fn expect_error(resp: ServerResponse) -> String {
    match resp {
        ServerResponse::Error { message } => message,
        _ => panic!("expected an error"),
    }
}

fn close(a: DVec3, b: DVec3) -> bool {
    (a - b).length() < 1e-6
}

/// Part Studio with one sketch (a line (0,0)-(5,0) plus a user point at (0,4) on Top) and one
/// offset plane. Returns `(sketch_id, plane_id)`.
fn part_studio_with_sketch_and_plane(engine: &mut ServerEngine) -> (u64, u64) {
    let mut sk = SketchData::new(0, "Ref Sketch".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(0.0, 0.0), DVec2::new(5.0, 0.0), DVec2::new(0.0, 4.0)];
    sk.curves = vec![SketchCurve::Line { id: LINE_ID, start_idx: 0, end_idx: 1 }];
    sk.user_points = vec![2];
    let s = snap(call(engine, PART_TAB, ClientRequest::UpsertSketch { sketch: sk }));
    let sketch_id = s.features.iter().find(|f| f.name() == "Ref Sketch").expect("sketch created").id();

    let plane = PlaneData::new_offset(0, "Ref Plane".into(), SketchPlaneRef::Datum(DatumPlane::Top), 10.0);
    let s = snap(call(engine, PART_TAB, ClientRequest::UpsertPlane { plane }));
    let plane_id = s.features.iter().find(|f| f.name() == "Ref Plane").expect("plane created").id();
    (sketch_id, plane_id)
}

#[test]
fn sketch_imports_into_assembly_and_planes_are_rejected() {
    let mut engine = ServerEngine::default();
    let (sketch_id, plane_id) = part_studio_with_sketch_and_plane(&mut engine);

    // Planes are rejected: as a placement source, as a plain feature, and as a new plane.
    let msg = expect_error(call(
        &mut engine,
        ASSY_TAB,
        ClientRequest::UpsertFeature {
            feature: FeatureNode::AssemblySketch(AssemblySketchData::new("Plane ref".into(), PART_TAB, plane_id)),
        },
    ));
    assert!(msg.contains("Planes cannot be imported"), "{msg}");
    let plane = PlaneData::new_offset(0, "Assy Plane".into(), SketchPlaneRef::Datum(DatumPlane::Top), 5.0);
    expect_error(call(&mut engine, ASSY_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Plane(plane.clone()) }));
    expect_error(call(&mut engine, ASSY_TAB, ClientRequest::UpsertPlane { plane }));
    // A placement is never accepted by a Part Studio.
    expect_error(call(
        &mut engine,
        PART_TAB,
        ClientRequest::UpsertFeature {
            feature: FeatureNode::AssemblySketch(AssemblySketchData::new("Wrong tab".into(), PART_TAB, sketch_id)),
        },
    ));
    let s = snap(call(&mut engine, ASSY_TAB, ClientRequest::SelectTab { tab_id: ASSY_TAB }));
    assert!(s.is_assembly);
    assert!(s.assembly_sketches.is_empty());

    // The sketch is accepted and positioned by the placement pose.
    let mut placement = AssemblySketchData::new("Imported sketch".into(), PART_TAB, sketch_id);
    placement.translation_mm = [10.0, 20.0, 30.0];
    placement.rotation_deg = [0.0, 0.0, 90.0];
    let s = snap(call(&mut engine, ASSY_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::AssemblySketch(placement) }));
    assert_eq!(s.last_error, None);
    assert_eq!(s.assembly_sketches.len(), 1);
    let placed = &s.assembly_sketches[0];
    assert_ne!(placed.id, 0);
    assert_eq!(placed.name, "Imported sketch");
    assert!(placed.visible);
    assert_eq!(placed.curves.len(), 1);
    let frame = placed.plane.frame();
    assert!(close(frame.origin, DVec3::new(10.0, 20.0, 30.0)));
    assert!(close(frame.u_axis, DVec3::Y), "u axis {:?}", frame.u_axis);
    assert!(close(frame.v_axis, -DVec3::X), "v axis {:?}", frame.v_axis);
    assert!(close(frame.normal, DVec3::Z));
    let line_end = frame.to_world(placed.points[1]);
    assert!(close(line_end, DVec3::new(10.0, 25.0, 30.0)), "{line_end:?}");
    let user_pt = frame.to_world(placed.points[2]);
    assert!(close(user_pt, DVec3::new(6.0, 20.0, 30.0)), "{user_pt:?}");

    // Rendered: the line's vertices and the user point land at the placed world positions.
    let geo = build_dynamic_overlay(&[placed], &SketchOverlayInput::default(), None);
    let line_pts: Vec<DVec3> = geo
        .line_verts
        .iter()
        .filter(|v| v.pos_id[3].to_bits() == LINE_ID)
        .map(|v| DVec3::new(v.pos_id[0] as f64, v.pos_id[1] as f64, v.pos_id[2] as f64))
        .collect();
    assert!(!line_pts.is_empty(), "placed sketch line not rendered");
    let near = |pts: &[DVec3], target: DVec3| pts.iter().any(|p| (*p - target).length() < 0.05);
    assert!(near(&line_pts, DVec3::new(10.0, 20.0, 30.0)));
    assert!(near(&line_pts, DVec3::new(10.0, 25.0, 30.0)));
    let sprite_pts: Vec<DVec3> = geo
        .points
        .iter()
        .map(|p| DVec3::new(p.pos_radius[0] as f64, p.pos_radius[1] as f64, p.pos_radius[2] as f64))
        .collect();
    assert!(near(&sprite_pts, DVec3::new(6.0, 20.0, 30.0)), "placed user point not rendered");

    // Hiding the placement hides it in the snapshot (and thus in the overlay).
    let s = snap(call(&mut engine, ASSY_TAB, ClientRequest::SetFeatureVisibility { feature_ids: vec![placed.id], visible: false }));
    assert!(!s.assembly_sketches[0].visible);
    let geo = build_dynamic_overlay(&[&s.assembly_sketches[0]], &SketchOverlayInput::default(), None);
    assert!(!geo.line_verts.iter().any(|v| v.pos_id[3].to_bits() == LINE_ID));

    // Editing the source sketch updates the placement; deleting it drops the placed view.
    let mut src = engine.part_studio_sketch(PART_TAB, sketch_id).cloned().expect("source sketch");
    src.points[1] = DVec2::new(8.0, 0.0);
    call(&mut engine, PART_TAB, ClientRequest::UpsertSketch { sketch: src });
    let s = snap(call(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot));
    let placed = &s.assembly_sketches[0];
    assert!(close(placed.plane.frame().to_world(placed.points[1]), DVec3::new(10.0, 28.0, 30.0)));
    call(&mut engine, PART_TAB, ClientRequest::DeleteFeature { feature_id: sketch_id });
    let s = snap(call(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot));
    assert!(s.assembly_sketches.is_empty());
}

#[test]
fn sketch_placement_survives_save_and_reload() {
    let mut engine = ServerEngine::default();
    let (sketch_id, _) = part_studio_with_sketch_and_plane(&mut engine);
    let mut placement = AssemblySketchData::new("Imported sketch".into(), PART_TAB, sketch_id);
    placement.translation_mm = [0.0, 0.0, 15.0];
    snap(call(&mut engine, ASSY_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::AssemblySketch(placement) }));

    let state = engine.to_document_state();
    let mut reloaded = ServerEngine::default();
    reloaded.load_document_state(&state);
    let s = snap(call(&mut reloaded, ASSY_TAB, ClientRequest::SelectTab { tab_id: ASSY_TAB }));
    assert_eq!(s.assembly_sketches.len(), 1);
    assert!(close(s.assembly_sketches[0].plane.frame().origin, DVec3::new(0.0, 0.0, 15.0)));
}
