//! `ClientRequest::validate`: decoded requests carrying NaN / infinity anywhere, or an
//! extrude of zero depth, are refused before they reach the engine.

use inventia_protocol::features::SketchPlaneRef;
use inventia_protocol::{ClientRequest, ExtrudeMode, SketchData, read_frame, write_frame};

fn extrude(depth_mm: f64, offset_mm: f64) -> ClientRequest {
    ClientRequest::AddExtrude {
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm,
        depth_expr: None,
        offset_expr: None,
    }
}

/// What a peer's bytes decode to: NaN survives bincode.
fn decoded(req: &ClientRequest) -> ClientRequest {
    let mut buf = Vec::new();
    write_frame(&mut buf, req).unwrap();
    read_frame(&mut buf.as_slice()).unwrap()
}

#[test]
fn non_finite_numbers_are_refused_wherever_they_are() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let err = decoded(&extrude(bad, 0.0)).validate().unwrap_err();
        assert!(err.contains("depth_mm"), "{err}");
        let err = decoded(&extrude(10.0, bad)).validate().unwrap_err();
        assert!(err.contains("offset_mm"), "{err}");
    }

    // Deep inside a sketch (a point of a DVec2 list).
    let mut sketch = SketchData::new(5, "Sketch".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
    sketch.points.push(glam::DVec2::new(1.0, 2.0));
    sketch.points.push(glam::DVec2::new(f64::NAN, 2.0));
    let err = decoded(&ClientRequest::UpsertSketch { sketch }).validate().unwrap_err();
    assert!(err.contains("points"), "{err}");

    // Fixed-size arrays.
    let err = ClientRequest::SendViewportState {
        tab_id: 1,
        eye_mm: [0.0, 0.0, f64::INFINITY],
        target_mm: [0.0; 3],
        up: [0.0, 0.0, 1.0],
        ortho_scale: 1.0,
        is_ortho: false,
        cursor_world_mm: None,
    }
    .validate()
    .unwrap_err();
    assert!(err.contains("eye_mm"), "{err}");
}

#[test]
fn extrude_depth_must_not_be_zero_but_may_be_negative() {
    assert!(extrude(0.0, 0.0).validate().unwrap_err().contains("depth"));
    assert!(extrude(-0.0, 0.0).validate().is_err());
    // Negative = the other direction (the extrude dialog's flip).
    assert_eq!(extrude(-12.5, 0.0).validate(), Ok(()));
    assert_eq!(extrude(12.5, -3.0).validate(), Ok(()));
    assert_eq!(ClientRequest::Ping.validate(), Ok(()));
}
