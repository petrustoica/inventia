//! Hiding many sketches at once, joining undo steps, and measuring bodies against each other.

use inventia_math::DatumPlane;
use inventia_math::{DVec2, SketchCurve};
use inventia_protocol::{ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FeatureNode, ServerResponse, SharedMesh, SketchData, SketchPlaneRef};
use inventia_server::ServerEngine;

fn call(engine: &mut ServerEngine, req: ClientRequest) -> ServerResponse {
    let mut tab = 1;
    engine.handle_client_request(1, &mut tab, req, 1).0
}

fn snap(engine: &mut ServerEngine, req: ClientRequest) -> Box<DocumentSnapshot> {
    match call(engine, req) {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

/// A 10 mm cube with its corner at `x`; returns the sketch's and the extrude's id.
fn cube(engine: &mut ServerEngine, x: f64) -> (u64, u64) {
    let mut sk = SketchData::new(0, format!("Sketch at {x}"), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)].map(|(u, v)| DVec2::new(x + u, v)).to_vec();
    sk.curves = (0..4).map(|i| SketchCurve::Line { id: i + 1, start_idx: i as usize, end_idx: (i as usize + 1) % 4 }).collect();
    let sketch_id = snap(engine, ClientRequest::UpsertSketch { sketch: sk }).features.last().unwrap().id();
    let s = snap(engine, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(ExtrudeData {
        id: 0,
        name: "Cube".into(),
        sketch_id,
        selected_regions: vec![],
        selected_faces: vec![],
        depth_mm: 10.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: vec![],
        merge_all: false,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    }) });
    (sketch_id, s.features.last().unwrap().id())
}

#[test]
fn hiding_all_sketches_is_one_request_that_rebuilds_nothing() {
    let mut engine = ServerEngine::default();
    let ids: Vec<u64> = [0.0, 20.0, 40.0].map(|x| cube(&mut engine, x).0).to_vec();
    let hidden = |s: &DocumentSnapshot| s.features.iter().filter(|f| matches!(f, FeatureNode::Sketch(s) if !s.visible)).count();
    assert_eq!(hidden(&snap(&mut engine, ClientRequest::GetSnapshot)), 3, "a sketch hides when a feature is made from it");
    let before = snap(&mut engine, ClientRequest::SetFeatureVisibility { feature_ids: ids.clone(), visible: true });
    let after = snap(&mut engine, ClientRequest::SetFeatureVisibility { feature_ids: ids.clone(), visible: false });
    assert_eq!((hidden(&before), hidden(&after)), (0, 3));
    assert!(before.parts.iter().zip(&after.parts).all(|(a, b)| SharedMesh::ptr_eq(&a.mesh, &b.mesh)), "the bodies are the same ones");
    let shown = snap(&mut engine, ClientRequest::SetFeatureVisibility { feature_ids: ids[..1].to_vec(), visible: true });
    assert_eq!(hidden(&shown), 2);
}

/// What only worked on the parts of a deleted feature goes too; what still has a part stays.
#[test]
fn deleting_a_sketch_takes_the_features_on_its_parts_along() {
    let mut engine = ServerEngine::default();
    let (first, _) = cube(&mut engine, 0.0);
    cube(&mut engine, 30.0);
    let s = snap(&mut engine, ClientRequest::GetSnapshot);
    let edge = |i: usize, last: bool| {
        let p = &s.parts[i];
        let mut lines = p.mesh.edges.iter().filter(|e| e.points_mm.len() == 2);
        let e = if last { lines.next_back() } else { lines.next() }.unwrap();
        inventia_protocol::EdgeRef { part_id: p.part_id, edge_id: e.edge_id, local_edge_index: e.local_edge_index, midpoint_mm: [0, 1, 2].map(|k| f64::from(e.points_mm[0][k] + e.points_mm[1][k]) * 0.5), pin: Default::default() }
    };
    for (name, edges) in [("On the first", vec![edge(0, false)]), ("On both", vec![edge(0, true), edge(1, true)])] {
        let f = inventia_protocol::FilletData { id: 0, name: name.into(), edges, radius_mm: 1.0 };
        assert_eq!(snap(&mut engine, ClientRequest::UpsertFeature { feature: FeatureNode::Fillet(f) }).last_error, None);
    }
    let s = snap(&mut engine, ClientRequest::DeleteFeature { feature_id: first });
    let names: Vec<_> = s.features.iter().map(|f| f.name().to_string()).collect();
    assert_eq!(names, ["Sketch at 30", "Cube", "On both"]);
    assert_eq!(snap(&mut engine, ClientRequest::Undo).last_error, None);
}

#[test]
fn joined_steps_are_undone_and_redone_together() {
    let mut engine = ServerEngine::default();
    cube(&mut engine, 0.0);
    let depth = snap(&mut engine, ClientRequest::GetSnapshot).undo_depth;
    cube(&mut engine, 20.0);
    cube(&mut engine, 40.0);
    let joined = snap(&mut engine, ClientRequest::JoinUndoSteps { depth });
    assert_eq!((joined.undo_depth, joined.parts.len()), (depth + 1, 3));
    let undone = snap(&mut engine, ClientRequest::Undo);
    assert_eq!((undone.undo_depth, undone.parts.len()), (depth, 1), "the edits before the group stay");
    assert_eq!(snap(&mut engine, ClientRequest::Redo).parts.len(), 3);
}

#[test]
fn bodies_are_measured_and_faces_know_their_feature() {
    let mut engine = ServerEngine::default();
    let made: Vec<u64> = [0.0, 6.0, 30.0].map(|x| cube(&mut engine, x).1).to_vec();
    let s = snap(&mut engine, ClientRequest::GetSnapshot);
    let ids: Vec<u64> = s.parts.iter().map(|p| u64::from(p.part_id)).collect();
    assert_eq!(ids.len(), 3);
    for (p, feature) in s.parts.iter().zip(&made) {
        assert!(p.mesh.faces.iter().all(|f| p.mesh.face_made_by(f.face_id, *feature)), "{}", p.name);
        assert!(!p.mesh.face_made_by(p.mesh.faces[0].face_id, 999), "{}", p.name);
    }
    let mut inspect = |ids: Vec<u64>, clearance_mm: f64| match call(&mut engine, ClientRequest::InspectBodies { ids, clearance_mm }) {
        ServerResponse::BodiesInspected { pairs, skipped } => {
            assert!(skipped.is_empty());
            pairs
        }
        _ => panic!("expected measurements"),
    };
    let only = inspect(vec![], -1.0);
    assert!(only.len() == 1 && (only[0].overlap_mm3 - 400.0).abs() < 1e-3 && (only[0].a, only[0].b) == (ids[0], ids[1]));
    let near = inspect(vec![ids[1], ids[2]], 20.0);
    assert!(near.len() == 1 && near[0].overlap_mm3 == 0.0 && (near[0].distance_mm - 14.0).abs() < 1e-6);
    assert!(inspect(vec![ids[1], ids[2]], 13.0).is_empty(), "farther apart than asked");
}

/// Features of different sessions can have ids that differ only in their upper half.
#[test]
fn what_a_feature_made_is_told_apart_across_sessions() {
    let mut first = ServerEngine::default();
    let (_, old) = cube(&mut first, 0.0);
    let mut second = ServerEngine::from_document_state(&first.to_document_state(), None);
    let same_low_half = (0..8).map(|i| cube(&mut second, 20.0 * f64::from(i + 1)).1).find(|id| *id as u32 == old as u32);
    let new = same_low_half.expect("a new session counts from the start again");
    assert_ne!(old, new);
    let s = snap(&mut second, ClientRequest::GetSnapshot);
    let made_by = |feature: u64| s.parts.iter().filter(|p| p.mesh.faces.iter().any(|f| p.mesh.face_made_by(f.face_id, feature))).count();
    assert_eq!((made_by(old), made_by(new)), (1, 1));
    let first_part = &s.parts[0];
    assert!(first_part.mesh.edges.iter().all(|e| first_part.mesh.makers_of_edge(e.local_edge_index).eq([old])));
}

/// A document opened again reuses what it computed before, and shows what a fresh one shows,
/// also when it changed in between.
#[test]
fn a_reopened_document_reuses_its_geometry() {
    let mut engine = ServerEngine::default();
    cube(&mut engine, 0.0);
    let closed = engine.to_document_state();
    cube(&mut engine, 20.0);
    let changed = engine.to_document_state();
    for state in [&closed, &changed] {
        let kernels = ServerEngine::from_document_state(&closed, None).take_kernels();
        let mut again = ServerEngine::outline(state, None, kernels);
        again.build(1, &|_| {});
        let mut fresh = ServerEngine::from_document_state(state, None);
        let (a, f) = (snap(&mut again, ClientRequest::GetSnapshot), snap(&mut fresh, ClientRequest::GetSnapshot));
        let bodies = |s: &DocumentSnapshot| s.parts.iter().map(|p| (p.part_id, p.name.clone(), p.mesh.content_hash())).collect::<Vec<_>>();
        assert_eq!(bodies(&a), bodies(&f));
        assert_eq!((a.tabs.len(), a.features.len(), a.undo_depth), (f.tabs.len(), f.features.len(), f.undo_depth));
    }
}
