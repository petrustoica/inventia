//! A Part Studio mate reference keeps its local offsets (translation, rotation, flip) when
//! its part is rebuilt: the anchored base frame follows the geometry and `resolved_frame`
//! re-applies the offsets on top of it.

use inventia_math::assembly_solver::MateAnchorKind;
use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec3, MateFrame};
use inventia_protocol::mate_anchor::part_frame_anchor;
use inventia_protocol::{AssemblyInstance, ClientRequest, DocumentSnapshot, FeatureNode, MateReferenceDef, ServerResponse, StudioTabId};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn call(engine: &mut ServerEngine, req: ClientRequest) -> Box<DocumentSnapshot> {
    let mut t = PART_TAB;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

fn close(a: [f64; 3], b: [f64; 3]) -> bool {
    (DVec3::from_array(a) - DVec3::from_array(b)).length() < 1e-6
}

fn connector<'a>(s: &'a DocumentSnapshot, name: &str) -> &'a MateReferenceDef {
    s.mate_references.iter().find(|m| m.name == name).expect("connector in snapshot")
}

#[test]
fn connector_offsets_survive_a_part_rebuild() {
    let mut engine = ServerEngine::default();
    // Demo L-bracket: the vertical boss covers x in [-40, -26], y in [-30, 35], top at z = 40.
    engine.load_demo_bracket_in_tab(PART_TAB);
    let s = call(&mut engine, ClientRequest::IsolatePart { part_id: None });
    let part_id = s.parts[0].part_id;
    let boss_top = [-33.0, 2.5, 40.0];

    let mut offset = MateReferenceDef::new(0, "Offset MC".into(), part_id, MateFrame::new(boss_top, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]));
    offset.offset_mm = [5.0, -3.0, 10.0];
    offset.rotation_deg = [0.0, 0.0, 90.0];
    call(&mut engine, ClientRequest::UpsertMateReference { connector: offset });

    let mut flipped = MateReferenceDef::new(0, "Flipped MC".into(), part_id, MateFrame::new(boss_top, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]));
    flipped.flip_z = true;
    flipped.visible = false;
    let s = call(&mut engine, ClientRequest::UpsertMateReference { connector: flipped });

    let mc = connector(&s, "Offset MC");
    assert!(mc.anchor.is_some(), "connector is anchored to the boss top face");
    let f = mc.resolved_frame();
    assert!(close(f.origin_local_mm, [-28.0, -0.5, 50.0]), "{:?}", f.origin_local_mm);
    assert!(close(f.x_axis_local, [0.0, 1.0, 0.0]), "{:?}", f.x_axis_local);
    assert!(close(f.z_axis_local, [0.0, 0.0, 1.0]));

    // Raise the boss by 20 mm (top 40 -> 60).
    let mut ext = s
        .features
        .iter()
        .find_map(|f| match f {
            FeatureNode::Extrude(e) if e.name == "Extrude 2" => Some(e.clone()),
            _ => None,
        })
        .expect("Extrude 2");
    ext.depth_mm += 20.0;
    let s = call(&mut engine, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(ext) });
    let top = s.parts[0].mesh.bounds.expect("bounds").max.z as f64;
    assert!((top - 60.0).abs() < 1e-3, "boss top moved to 60, got {top}");

    let mc = connector(&s, "Offset MC");
    assert_eq!(mc.offset_mm, [5.0, -3.0, 10.0]);
    assert_eq!(mc.rotation_deg, [0.0, 0.0, 90.0]);
    assert!(mc.visible);
    assert!(close(mc.frame.origin_local_mm, [-33.0, 2.5, 60.0]), "base frame follows the face: {:?}", mc.frame.origin_local_mm);
    let f = mc.resolved_frame();
    assert!(close(f.origin_local_mm, [-28.0, -0.5, 70.0]), "{:?}", f.origin_local_mm);
    assert!(close(f.x_axis_local, [0.0, 1.0, 0.0]), "{:?}", f.x_axis_local);
    assert!(close(f.z_axis_local, [0.0, 0.0, 1.0]));

    let mc = connector(&s, "Flipped MC");
    assert!(mc.flip_z && !mc.visible);
    let f = mc.resolved_frame();
    assert!(close(f.origin_local_mm, [-33.0, 2.5, 60.0]), "{:?}", f.origin_local_mm);
    assert!(close(f.z_axis_local, [0.0, 0.0, -1.0]), "{:?}", f.z_axis_local);

    // The per-part copies carry the same offsets.
    let part_mc = s.parts[0].mate_references.iter().find(|m| m.name == "Offset MC").expect("part copy");
    assert_eq!(part_mc.resolved_frame(), connector(&s, "Offset MC").resolved_frame());
}

/// A reference on the Part Studio origin, mated to the assembly origin, puts the part exactly
/// where it is in the Part Studio, and stays on the origin when the part is edited.
#[test]
fn an_origin_reference_mated_to_the_assembly_origin_keeps_the_part_studio_pose() {
    let mut engine = ServerEngine::default();
    engine.load_demo_bracket_in_tab(PART_TAB);
    let s = call(&mut engine, ClientRequest::IsolatePart { part_id: None });
    let part_id = s.parts[0].part_id;
    let mut origin = MateReferenceDef::new(0, "Origin".into(), part_id, MateFrame::default());
    origin.anchor = Some(part_frame_anchor(part_id, MateFrame::default()));
    let s = call(&mut engine, ClientRequest::UpsertMateReference { connector: origin });
    let frame = connector(&s, "Origin").resolved_frame();

    let mut tab = ASSY_TAB;
    let mut in_assembly = |engine: &mut ServerEngine, req| match engine.handle_client_request(1, &mut tab, req, 1).0 {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    };
    let instance = AssemblyInstance {
        instance_id: 0,
        name: "Bracket".into(),
        source_tab_id: PART_TAB,
        source_part_id: part_id,
        translation_mm: [55.0, -20.0, 13.0],
        rotation_deg: [30.0, 45.0, 10.0],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: false,
        source_version_tag: None,
        sub: None,
    };
    let s = in_assembly(&mut engine, ClientRequest::UpsertAssemblyInstances { instances: vec![instance], fixed_instance_id: None });
    let id = s.assembly_instances[0].instance_id;
    let mate = AssemblyMateSpec {
        kind: AssemblyMateKind::Fastened,
        name: "To origin".into(),
        instance_a: id,
        connector_a: frame,
        instance_b: 0,
        connector_b: MateFrame::default(),
        ..Default::default()
    };
    let s = in_assembly(&mut engine, ClientRequest::UpsertAssemblyMate { mate });
    let i = &s.assembly_instances[0];
    assert!(close(i.translation_mm, [0.0; 3]) && close(i.rotation_deg, [0.0; 3]), "{:?} {:?}", i.translation_mm, i.rotation_deg);
    assert_eq!(s.assembly_mates[0].anchor_a.as_ref().map(|a| a.kind), Some(MateAnchorKind::PartFrame));
}
