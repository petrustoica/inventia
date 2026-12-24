//! A STEP file written by Inventia carries part names, colours and materials; importing
//! it restores them on the new parts (through the public request layer).

use inventia_kernel::refresh_sketch_loops;
use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FeatureNode, PartMaterial, ServerResponse, SketchData, SketchPlaneRef,
    SketchSegment, StudioTabId,
};
use inventia_server::ServerEngine;

const TAB: StudioTabId = 1;

fn call(engine: &mut ServerEngine, req: ClientRequest) -> ServerResponse {
    let mut t = TAB;
    engine.handle_client_request(1, &mut t, req, 1).0
}

fn snap(engine: &mut ServerEngine, req: ClientRequest) -> DocumentSnapshot {
    match call(engine, req) {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

/// A rectangle sketch at `x0..x0+w` x `0..h` extruded `depth` as a new part.
fn add_block(engine: &mut ServerEngine, x0: f64, w: f64, h: f64, depth: f64) {
    let (sid, eid) = (engine.alloc_id(), engine.alloc_id());
    let mut sk = SketchData::new(sid, format!("S{sid}"), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(x0, 0.0), DVec2::new(x0 + w, 0.0), DVec2::new(x0 + w, h), DVec2::new(x0, h)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    refresh_sketch_loops(&mut sk);
    let ex = FeatureNode::Extrude(ExtrudeData {
        id: eid,
        name: format!("Extrude {eid}"),
        sketch_id: sid,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: depth,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    });
    for feature in [FeatureNode::Sketch(sk), ex] {
        let s = snap(engine, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
}

#[test]
fn step_import_restores_part_names_colours_and_materials() {
    let mut src = ServerEngine::default();
    add_block(&mut src, 0.0, 20.0, 10.0, 5.0);
    add_block(&mut src, 50.0, 30.0, 10.0, 8.0);
    let ids: Vec<u32> = snap(&mut src, ClientRequest::GetSnapshot).parts.iter().map(|p| p.part_id).collect();
    assert_eq!(ids.len(), 2);
    let custom = PartMaterial { name: "Foam X".into(), density_g_cm3: 0.4, ..PartMaterial::steel() };
    call(&mut src, ClientRequest::RenamePart { part_id: ids[0], name: "Bracket Ø20".into() });
    call(&mut src, ClientRequest::RenamePart { part_id: ids[1], name: "Cover".into() });
    call(&mut src, ClientRequest::SetPartColor { part_ids: vec![ids[0]], color_rgba: [0.9, 0.1, 0.2, 1.0] });
    call(&mut src, ClientRequest::SetPartColor { part_ids: vec![ids[1]], color_rgba: [0.2, 0.6, 0.3, 1.0] });
    call(&mut src, ClientRequest::SetPartMaterial { part_ids: vec![ids[0]], material: Some(PartMaterial::steel()) });
    call(&mut src, ClientRequest::SetPartMaterial { part_ids: vec![ids[1]], material: Some(custom.clone()) });

    let path = std::env::temp_dir().join(format!("inventia_step_import_meta_{}.step", std::process::id()));
    let path_s = path.to_string_lossy().into_owned();
    assert!(matches!(call(&mut src, ClientRequest::ExportStep { path: path_s.clone() }), ServerResponse::StepExported { .. }));

    let mut dst = ServerEngine::default();
    let s = snap(&mut dst, ClientRequest::ImportStep { path: path_s });
    assert_eq!(s.last_error, None);
    assert_eq!(s.parts.len(), 2);
    let find = |n: &str| s.parts.iter().find(|p| p.name == n).unwrap_or_else(|| panic!("no part named {n}: {:?}", s.parts.iter().map(|p| &p.name).collect::<Vec<_>>()));
    let (a, b) = (find("Bracket Ø20"), find("Cover"));
    for (got, want) in a.color_rgba.iter().zip([0.9f32, 0.1, 0.2, 1.0]).chain(b.color_rgba.iter().zip([0.2, 0.6, 0.3, 1.0])) {
        assert!((got - want).abs() < 2e-3, "colour {:?} {:?}", a.color_rgba, b.color_rgba);
    }
    assert_eq!(a.material, Some(PartMaterial::steel()));
    assert_eq!(b.material.as_ref().map(|m| (m.name.as_str(), m.density_g_cm3)), Some(("Foam X", 0.4)));
    let _ = std::fs::remove_file(&path);
}
