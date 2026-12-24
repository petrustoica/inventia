//! A sketch line that references an origin plane follows that plane on every rebuild.

use inventia_math::{DVec2, DatumPlane, SketchConstraint, SketchCurve};
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, ExternalRefBinding, ExternalRefSource, FeatureNode, PlaneData, ServerResponse, SketchData, SketchPlaneRef,
};
use inventia_server::ServerEngine;

fn snap(engine: &mut ServerEngine, req: ClientRequest) -> DocumentSnapshot {
    let mut tab = 1;
    match engine.handle_client_request(1, &mut tab, req, 1).0 {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

/// A sketch on `plane` with a reference line to `datum`, stored in the wrong place.
fn sketch(plane: SketchPlaneRef, datum: DatumPlane) -> SketchData {
    let mut sk = SketchData::new(50, "S".into(), plane);
    sk.points = vec![DVec2::new(3.0, 1.0), DVec2::new(4.0, 9.0)];
    sk.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
    sk.next_curve_id_counter = 2;
    sk.construction_curves = vec![1];
    sk.constraints = vec![SketchConstraint::FixCurve { curve_id: 1 }];
    sk.external_bindings = vec![ExternalRefBinding {
        source: ExternalRefSource::DatumPlane { plane: datum },
        local_pt_indices: vec![0, 1],
        local_curve_id: Some(1),
        dangling: false,
    }];
    sk
}

fn reference(s: &DocumentSnapshot) -> (bool, Vec<inventia_math::DVec3>) {
    let sk = s.features.iter().find_map(|f| if let FeatureNode::Sketch(k) = f { Some(k) } else { None }).expect("sketch");
    (sk.external_bindings[0].dangling, sk.points.iter().map(|p| sk.plane.frame().to_world(*p)).collect())
}

#[test]
fn a_reference_to_an_origin_plane_is_rebuilt_on_that_plane() {
    // The stored line is nowhere near the plane; the rebuild puts it there.
    let mut engine = ServerEngine::default();
    let offset = PlaneData::new_offset(40, "P".into(), SketchPlaneRef::Datum(DatumPlane::Front), 7.0);
    let frame = offset.frame;
    snap(&mut engine, ClientRequest::UpsertFeature { feature: FeatureNode::Plane(offset) });
    let s = snap(&mut engine, ClientRequest::UpsertSketch { sketch: sketch(SketchPlaneRef::CustomPlane { plane_id: 40, frame }, DatumPlane::Right) });
    let (dangling, points) = reference(&s);
    assert!(!dangling);
    assert!(points.iter().all(|p| p.x.abs() < 1e-6) && points[0].distance(points[1]) > 100.0, "on the Right plane: {points:?}");

    // Moved onto a parallel plane it has no line any more: reported, not moved.
    let s = snap(&mut engine, ClientRequest::UpsertSketch { sketch: sketch(SketchPlaneRef::Datum(DatumPlane::Right), DatumPlane::Right) });
    assert!(reference(&s).0);
}
