//! Replicate takes circular EDGE targets. A screw mated to the rim of a countersunk
//! (conical) hole, which has no cylinder face, is replicated onto every rim of the same radius;
//! rims of another radius are skipped.

use inventia_kernel::refresh_sketch_loops;
use inventia_math::assembly_solver::MateAnchorKind;
use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec2, DVec3, DatumPlane, MateFrame, SketchCurve};
use inventia_protocol::mate_anchor::{circular_edge_frame_and_signature, replicate_seed_face};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, ExtrudeData, ExtrudeMode, FaceSurfaceKind, FeatureNode, PartBody, RevolveAxis,
    RevolveData, ServerResponse, SketchData, SketchPlaneRef, SketchSegment, StudioTabId,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn req(engine: &mut ServerEngine, tab: StudioTabId, r: ClientRequest) -> ServerResponse {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, r, 1).0
}

fn polygon_sketch(id: u64, name: &str, plane: DatumPlane, pts: &[[f64; 2]]) -> SketchData {
    let mut sk = SketchData::new(id, name.into(), SketchPlaneRef::Datum(plane));
    sk.points = pts.iter().map(|p| DVec2::new(p[0], p[1])).collect();
    let n = pts.len();
    sk.segments = (0..n).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % n }).collect();
    sk.curves = sk
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    refresh_sketch_loops(&mut sk);
    sk
}

/// 100 x 50 x 10 plate centred on the origin with a conical (countersunk) through hole on the Z
/// axis: rim radius ~4.83 at the top (z = 10), ~3.17 at the bottom (z = 0), no cylinder face.
fn countersunk_plate(engine: &mut ServerEngine) -> PartBody {
    let (s1, e1, s2, r2) = (engine.alloc_id(), engine.alloc_id(), engine.alloc_id(), engine.alloc_id());
    let plate = polygon_sketch(s1, "Plate", DatumPlane::Top, &[[-50.0, -25.0], [50.0, -25.0], [50.0, 25.0], [-50.0, 25.0]]);
    // Front plane: u = X, v = Z. Half profile of the cone, revolved about world Z.
    let cone = polygon_sketch(s2, "Countersink", DatumPlane::Front, &[[0.0, -1.0], [3.0, -1.0], [5.0, 11.0], [0.0, 11.0]]);
    let extrude = FeatureNode::Extrude(ExtrudeData {
        id: e1,
        name: "Plate Extrude".into(),
        sketch_id: s1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 10.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    });
    let revolve = FeatureNode::Revolve(RevolveData {
        id: r2,
        name: "Countersink Cut".into(),
        sketch_id: s2,
        selected_regions: Vec::new(),
        axis: RevolveAxis::WorldZ,
        angle_deg: 360.0,
        symmetric: false,
        mode: ExtrudeMode::Remove,
        target_parts: Vec::new(),
        merge_all: true,
    });
    for feature in [FeatureNode::Sketch(plate), extrude, FeatureNode::Sketch(cone), revolve] {
        match req(engine, PART_TAB, ClientRequest::UpsertFeature { feature }) {
            ServerResponse::Snapshot(s) => assert!(s.last_error.is_none(), "{:?}", s.last_error),
            other => panic!("{other:?}"),
        }
    }
    let ServerResponse::Snapshot(s) = req(engine, PART_TAB, ClientRequest::GetSnapshot) else { panic!() };
    assert_eq!(s.parts.len(), 1);
    s.parts[0].clone()
}

/// `(edge_id, local_edge_index)` of the circular edge of `part` centred at `center`.
fn rim(part: &PartBody, center: [f64; 3]) -> (u32, u32) {
    part.mesh
        .edges
        .iter()
        .find(|e| {
            circular_edge_frame_and_signature(part, e.edge_id, e.local_edge_index)
                .is_some_and(|(f, _)| (DVec3::from_array(f.origin_local_mm) - DVec3::from_array(center)).length() < 1e-3)
        })
        .map(|e| (e.edge_id, e.local_edge_index))
        .expect("circular rim")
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

#[test]
fn seed_on_a_bare_hole_rim_replicates_onto_matching_rims() {
    let mut engine = ServerEngine::default();
    let part = countersunk_plate(&mut engine);
    assert!(
        !part.mesh.faces.iter().any(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { .. })),
        "the countersunk hole has no cylinder face"
    );
    let top = rim(&part, [0.0, 0.0, 10.0]);
    let bottom = rim(&part, [0.0, 0.0, 0.0]);

    // Plates 101 (grounded), 103, 104; "screw" 102 (a plate copy) mated onto the top rim of 101.
    for inst in [
        instance(101, part.part_id, [0.0; 3], true),
        instance(102, part.part_id, [5.0, 5.0, 30.0], false),
        instance(103, part.part_id, [200.0, 0.0, 0.0], true),
        instance(104, part.part_id, [0.0, 100.0, 0.0], true),
    ] {
        req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: inst });
    }
    let rim_frame = MateFrame::new([0.0, 0.0, 10.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let seed = AssemblyMateSpec {
        id: 0,
        name: "Screw".into(),
        kind: AssemblyMateKind::Fastened,
        instance_a: 101,
        connector_a: rim_frame,
        instance_b: 102,
        connector_b: MateFrame::new([0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ..Default::default()
    };
    let ServerResponse::Snapshot(s) = req(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyMate { mate: seed }) else { panic!() };
    let seed = s.assembly_mates[0].clone();
    let anchor = seed.anchor_a.clone().expect("seed side A anchored");
    assert_eq!((anchor.kind, anchor.edge_id, anchor.local_edge_index), (MateAnchorKind::CircularEdgeCenter, top.0, top.1));
    assert!(replicate_seed_face(&part, &seed.connector_a, Some(&anchor)).is_err(), "no face to resolve a face seed to");
    let screw = s.assembly_instances.iter().find(|i| i.instance_id == 102).unwrap().translation_mm;

    let resp = req(
        &mut engine,
        ASSY_TAB,
        ClientRequest::ReplicateInstance {
            source_instance_id: 102,
            seed_mate_id: seed.id,
            target_faces: vec![],
            target_edges: vec![(103, top.0, top.1), (104, top.0, top.1), (103, bottom.0, bottom.1), (101, top.0, top.1)],
        },
    );
    let ServerResponse::Snapshot(s) = resp else { panic!("{resp:?}") };
    let replies = std::mem::take(&mut engine.pending_replies);
    let Some(ServerResponse::ReplicateReport { created_instance_ids, skipped, skipped_edges }) = replies.first() else {
        panic!("expected a ReplicateReport, got {replies:?}")
    };
    assert!(skipped.is_empty());
    assert_eq!(created_instance_ids.len(), 2, "{skipped_edges:?}");
    let reasons: Vec<&str> = skipped_edges.iter().map(|(_, _, r)| r.as_str()).collect();
    assert_eq!(reasons, vec!["edge differs from the seed edge (radius)", "already mated by the seed"]);

    for (k, (target, offset)) in [(103u64, [200.0, 0.0, 0.0]), (104, [0.0, 100.0, 0.0])].into_iter().enumerate() {
        let id = created_instance_ids[k];
        let t = s.assembly_instances.iter().find(|i| i.instance_id == id).expect("replica").translation_mm;
        let want = [screw[0] + offset[0], screw[1] + offset[1], screw[2] + offset[2]];
        assert!((DVec3::from_array(t) - DVec3::from_array(want)).length() < 1e-4, "replica on {target}: {t:?} vs {want:?}");
        let mate = s.assembly_mates.iter().find(|m| m.instance_b == id).expect("generated mate");
        assert_eq!(mate.instance_a, target);
        let a = mate.anchor_a.as_ref().expect("anchored on the target rim");
        assert_eq!((a.kind, a.edge_id, a.local_edge_index), (MateAnchorKind::CircularEdgeCenter, top.0, top.1));
        assert!(mate.status.is_none(), "{:?}", mate.status);
    }
}
