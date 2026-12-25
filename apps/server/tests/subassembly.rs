//! An assembly inside another one stands there as one body and follows its own tab.

use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec2, DatumPlane, MateFrame, SketchCurve};
use inventia_protocol::{AssemblyInstance, ClientRequest, DocumentSnapshot, ExtrudeData, ExtrudeMode, FeatureNode, ServerResponse, SketchData, SketchPlaneRef, StudioTabId};
use inventia_server::ServerEngine;

const PART: StudioTabId = 1;
const INNER: StudioTabId = 2;

struct Doc {
    engine: ServerEngine,
    outer: StudioTabId,
}

fn ask(engine: &mut ServerEngine, tab: StudioTabId, r: ClientRequest) -> Result<DocumentSnapshot, String> {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, r, 1).0 {
        ServerResponse::Snapshot(s) => Ok(*s),
        ServerResponse::Error { message } => Err(message),
        ServerResponse::InstancePosesUpdated { .. } => ask(engine, t, ClientRequest::GetSnapshot),
        other => panic!("{other:?}"),
    }
}

fn instance(name: &str, at: [f64; 3]) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: 0,
        name: name.into(),
        source_tab_id: PART,
        source_part_id: 1,
        translation_mm: at,
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: false,
        source_version_tag: None,
        sub: None,
    }
}

impl Doc {
    /// A 10 mm cube, an assembly of two of them 30 mm apart, and an empty assembly.
    fn new() -> Self {
        let mut engine = ServerEngine::default();
        let mut s = SketchData::new(0, "Sketch 1".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        s.points = vec![DVec2::new(0.0, 0.0), DVec2::new(10.0, 0.0), DVec2::new(10.0, 10.0), DVec2::new(0.0, 10.0)];
        s.curves = (0..4).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % 4 }).collect();
        s.recompute_loops();
        let made = ask(&mut engine, PART, ClientRequest::UpsertFeature { feature: FeatureNode::Sketch(s) }).unwrap();
        let sketch_id = made.features[0].id();
        let cube = ExtrudeData {
            id: 0, name: "Extrude 1".into(), sketch_id, selected_regions: vec![], selected_faces: vec![], depth_mm: 10.0, symmetric: false, mode: ExtrudeMode::New,
            target_parts: vec![], merge_all: true, offset_mm: 0.0, depth_expr: None, offset_expr: None,
        };
        ask(&mut engine, PART, ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(cube) }).unwrap();
        for (n, x) in [("A", 0.0), ("B", 30.0)] {
            ask(&mut engine, INNER, ClientRequest::UpsertAssemblyInstance { instance: instance(n, [x, 0.0, 0.0]) }).unwrap();
        }
        let made = ask(&mut engine, INNER, ClientRequest::CreateTab { name: "Outer".into(), kind: inventia_protocol::StudioTabKind::Assembly }).unwrap();
        let outer = made.tabs.iter().find(|t| t.name == "Outer").unwrap().id;
        Self { engine, outer }
    }

    fn ask(&mut self, r: ClientRequest) -> Result<DocumentSnapshot, String> {
        ask(&mut self.engine, self.outer, r)
    }

    fn insert(&mut self, at: [f64; 3], turn: [f64; 3]) -> DocumentSnapshot {
        self.ask(ClientRequest::InsertSubassembly { tab_id: INNER, translation_mm: at, rotation_deg: turn }).unwrap()
    }

    fn places(&mut self) -> Vec<[i64; 3]> {
        self.ask(ClientRequest::GetSnapshot).unwrap().assembly_instances.iter().map(|i| i.translation_mm.map(|v| v.round() as i64)).collect()
    }
}

#[test]
fn a_subassembly_stands_where_it_is_put_and_moves_as_one() {
    let mut d = Doc::new();
    let s = d.insert([100.0, 0.0, 0.0], [0.0, 0.0, 90.0]);
    assert_eq!((s.assembly_instances.len(), s.folders[0].item_ids.len()), (2, 2));
    assert_eq!(d.places(), [[100, 0, 0], [100, 30, 0]], "turned as a whole");
    // One part is moved: the other goes along.
    let mut b = s.assembly_instances[1].clone();
    b.translation_mm[2] += 7.0;
    d.ask(ClientRequest::UpsertAssemblyInstance { instance: b.clone() }).unwrap();
    assert_eq!(d.places(), [[100, 0, 7], [100, 30, 7]]);
    b.translation_mm[0] = 200.0;
    d.ask(ClientRequest::DragAssemblyInstances { instances: vec![b.clone()], dragged_ids: vec![b.instance_id], commit: true }).unwrap();
    assert_eq!(d.places(), [[200, 0, 7], [200, 30, 7]]);
    d.ask(ClientRequest::Undo).unwrap();
    assert_eq!(d.places(), [[100, 0, 7], [100, 30, 7]]);
}

#[test]
fn a_subassembly_follows_its_own_tab() {
    let mut d = Doc::new();
    d.insert([0.0, 100.0, 0.0], [0.0; 3]);
    d.insert([0.0, 200.0, 0.0], [0.0; 3]);
    // Moved, added and removed there.
    let inner = ask(&mut d.engine, INNER, ClientRequest::GetSnapshot).unwrap();
    let mut b = inner.assembly_instances[1].clone();
    b.translation_mm = [50.0, 0.0, 0.0];
    ask(&mut d.engine, INNER, ClientRequest::UpsertAssemblyInstance { instance: b }).unwrap();
    assert_eq!(d.places(), [[0, 100, 0], [50, 100, 0], [0, 200, 0], [50, 200, 0]]);
    ask(&mut d.engine, INNER, ClientRequest::UpsertAssemblyInstance { instance: instance("C", [0.0, 0.0, 40.0]) }).unwrap();
    let mut six = d.places();
    six.sort_unstable();
    assert_eq!(six, [[0, 100, 0], [0, 100, 40], [0, 200, 0], [0, 200, 40], [50, 100, 0], [50, 200, 0]]);
    ask(&mut d.engine, INNER, ClientRequest::DeleteAssemblyInstance { instance_id: inner.assembly_instances[0].instance_id }).unwrap();
    let s = d.ask(ClientRequest::GetSnapshot).unwrap();
    assert_eq!(s.assembly_instances.len(), 4);
    assert!(s.folders.iter().all(|f| f.item_ids.len() == 2), "{:?}", s.folders);
    assert_eq!(s.assembly_instances.iter().map(|i| &i.name).collect::<std::collections::HashSet<_>>().len(), 4, "every name once");
}

/// A mate moves the whole body, and what it is mated to in its own assembly plays no part.
#[test]
fn a_mate_pulls_the_whole_subassembly() {
    let mut d = Doc::new();
    d.ask(ClientRequest::UpsertAssemblyInstance { instance: AssemblyInstance { grounded: true, ..instance("Base", [0.0; 3]) } }).unwrap();
    let s = d.insert([500.0, 40.0, 3.0], [0.0, 0.0, 20.0]);
    let (base, b) = (s.assembly_instances[0].instance_id, s.assembly_instances[2].instance_id);
    let up = |z: f64| MateFrame::new([5.0, 5.0, z], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let mate = |a, b| AssemblyMateSpec { name: "Fix".into(), kind: AssemblyMateKind::Fastened, instance_a: a, connector_a: up(10.0), instance_b: b, connector_b: up(0.0), ..Default::default() };
    let s = d.ask(ClientRequest::UpsertAssemblyMate { mate: mate(base, b) }).unwrap();
    assert_eq!(s.assembly_mates[0].status, None);
    // B sits on the base; A stays 30 mm to its left.
    assert_eq!(d.places(), [[0, 0, 0], [-30, 0, 10], [0, 0, 10]]);
    // Moved apart in its own tab, it is B that stays on the base.
    let inner = ask(&mut d.engine, INNER, ClientRequest::GetSnapshot).unwrap();
    let far = AssemblyInstance { translation_mm: [80.0, 0.0, 0.0], ..inner.assembly_instances[1].clone() };
    ask(&mut d.engine, INNER, ClientRequest::UpsertAssemblyInstance { instance: far }).unwrap();
    assert_eq!(d.places(), [[0, 0, 0], [-80, 0, 10], [0, 0, 10]]);
    let a = s.assembly_instances[1].instance_id;
    assert!(d.ask(ClientRequest::UpsertAssemblyMate { mate: mate(a, b) }).unwrap_err().contains("one subassembly"));
}

#[test]
fn a_subassembly_is_deleted_whole_or_set_free() {
    let mut d = Doc::new();
    let s = d.insert([0.0; 3], [0.0; 3]);
    d.ask(ClientRequest::DeleteAssemblyInstance { instance_id: s.assembly_instances[0].instance_id }).unwrap();
    let left = d.ask(ClientRequest::GetSnapshot).unwrap();
    assert!(left.assembly_instances.is_empty() && left.folders.is_empty());
    let s = d.insert([0.0; 3], [0.0; 3]);
    let s = d.ask(ClientRequest::DetachSubassembly { folder_id: s.folders[0].id }).unwrap();
    let mut a = s.assembly_instances[0].clone();
    a.translation_mm = [0.0, 0.0, 99.0];
    d.ask(ClientRequest::UpsertAssemblyInstance { instance: a }).unwrap();
    assert_eq!(d.places(), [[0, 0, 99], [30, 0, 0]], "only one moved");
}

/// Assemblies in assemblies follow through every level, and none goes into itself.
#[test]
fn subassemblies_nest() {
    let mut d = Doc::new();
    d.insert([0.0, 100.0, 0.0], [0.0; 3]);
    let outer = d.outer;
    let made = d.ask(ClientRequest::CreateTab { name: "Top".into(), kind: inventia_protocol::StudioTabKind::Assembly }).unwrap();
    d.outer = made.tabs.iter().find(|t| t.name == "Top").unwrap().id;
    let top = d.outer;
    d.ask(ClientRequest::InsertSubassembly { tab_id: outer, translation_mm: [0.0, 0.0, 9.0], rotation_deg: [0.0; 3] }).unwrap();
    assert_eq!(d.places(), [[0, 100, 9], [30, 100, 9]]);
    ask(&mut d.engine, INNER, ClientRequest::UpsertAssemblyInstance { instance: instance("C", [60.0, 0.0, 0.0]) }).unwrap();
    assert_eq!(d.places(), [[0, 100, 9], [30, 100, 9], [60, 100, 9]]);
    let into = |tab: StudioTabId, what: StudioTabId, d: &mut Doc| ask(&mut d.engine, tab, ClientRequest::InsertSubassembly { tab_id: what, translation_mm: [0.0; 3], rotation_deg: [0.0; 3] });
    assert!(into(INNER, top, &mut d).unwrap_err().contains("itself"));
    assert!(into(top, top, &mut d).unwrap_err().contains("itself"));
    assert!(into(top, PART, &mut d).unwrap_err().contains("not an assembly"));
}
