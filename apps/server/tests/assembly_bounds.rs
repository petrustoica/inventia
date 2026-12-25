//! An Assembly tab snapshot carries the world bounds of its visible instances (instance
//! poses applied) in `scene.bounds`, so fit-all and the view cube frame the assembly; an empty
//! assembly has none.

use inventia_kernel::refresh_sketch_loops;
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FeatureNode, ServerResponse, SketchData, SketchPlaneRef,
    SketchSegment, StudioTabId,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn snap(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> DocumentSnapshot {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

/// 20 x 10 rectangle (`0..20` x `0..10`) on the Top plane, extruded 5 mm.
fn block(engine: &mut ServerEngine) -> DocumentSnapshot {
    let (sk_id, ex_id) = (engine.alloc_id(), engine.alloc_id());
    let mut sk = SketchData::new(sk_id, "Rect".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(0.0, 0.0), DVec2::new(20.0, 0.0), DVec2::new(20.0, 10.0), DVec2::new(0.0, 10.0)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk.curves = sk
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    refresh_sketch_loops(&mut sk);
    snap(engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(sk) });
    let ex = ExtrudeData {
        id: ex_id,
        name: "Block".into(),
        sketch_id: sk_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 5.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: false,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    };
    snap(engine, PART_TAB, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(ex) })
}

fn instance(id: u64, part_id: u32, translation_mm: [f64; 3], rotation_deg: [f64; 3], visible: bool) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: id,
        name: format!("I{id}"),
        source_tab_id: PART_TAB,
        source_part_id: part_id,
        translation_mm,
        rotation_deg,
        visible,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: true,
        source_version_tag: None,
        sub: None,
    }
}

fn close(a: [f32; 3], b: [f64; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| (*x as f64 - y).abs() < 1e-3)
}

#[test]
fn assembly_snapshot_bounds_cover_visible_instances_in_world_space() {
    let mut engine = ServerEngine::default();
    let s = block(&mut engine);
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let part_id = s.parts[0].part_id;

    let s = snap(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    assert!(s.is_assembly);
    assert_eq!(s.scene.bounds, None, "an empty assembly has no bounds");

    // One instance moved by (100, 0, 0); a second turned 90 deg about Z and lifted by 50;
    // a third, hidden, far away.
    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(11, part_id, [100.0, 0.0, 0.0], [0.0; 3], true) });
    let s = snap(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    let b = s.scene.bounds.expect("bounds of one instance");
    assert!(close(b.min.to_array(), [100.0, 0.0, 0.0]) && close(b.max.to_array(), [120.0, 10.0, 5.0]), "{b:?}");

    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(12, part_id, [0.0, 0.0, 50.0], [0.0, 0.0, 90.0], true) });
    snap(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(13, part_id, [-1000.0, 0.0, 0.0], [0.0; 3], false) });
    let s = snap(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    let b = s.scene.bounds.expect("bounds");
    // Rotated block: x in -10..0, y in 0..20, z in 50..55.
    assert!(close(b.min.to_array(), [-10.0, 0.0, 0.0]) && close(b.max.to_array(), [120.0, 20.0, 55.0]), "{b:?}");
}
