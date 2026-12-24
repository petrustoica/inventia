//! Drawing tabs are a real tab kind holding a sheet and views (source, direction,
//! scale, sheet position); they round-trip through bincode / JSON and a vault save / load.

use inventia_protocol::cloud::DocumentState;
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, DrawingDef, DrawingSheet, DrawingView, DrawingViewDirection, DrawingViewSource,
    SavedStudioTab, ServerResponse, SheetOrientation, SheetSize, StudioTabId, StudioTabKind,
};
use inventia_server::ServerEngine;
use inventia_vault::Vault;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn call(engine: &mut ServerEngine, tab: &mut StudioTabId, req: ClientRequest) -> Box<DocumentSnapshot> {
    match engine.handle_client_request(1, tab, req, 1).0 {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

fn expect_error(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> String {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Error { message } => message,
        _ => panic!("expected an error"),
    }
}

fn view(source: DrawingViewSource, direction: DrawingViewDirection, scale: f64, position_mm: [f64; 2]) -> DrawingView {
    DrawingView { id: 0, name: format!("{direction:?}"), source, direction, scale, position_mm }
}

#[test]
fn drawing_tab_holds_sheet_and_views_and_survives_save_and_load() {
    let mut engine = ServerEngine::default();
    engine.load_demo_bracket_in_tab(PART_TAB);
    let mut t = PART_TAB;
    let part_id = call(&mut engine, &mut t, ClientRequest::GetSnapshot).parts[0].part_id;

    // A real Drawing tab, made active.
    let s = call(&mut engine, &mut t, ClientRequest::CreateTab { name: "Drawing 1".into(), kind: StudioTabKind::Drawing });
    let drawing_tab = s.active_tab_id;
    assert_eq!(t, drawing_tab);
    let summary = s.tabs.iter().find(|x| x.id == drawing_tab).expect("listed");
    assert_eq!(summary.kind, StudioTabKind::Drawing);
    assert!(!s.is_assembly && s.features.is_empty() && s.parts.is_empty());
    assert_eq!(s.drawing, Some(DrawingDef::default()), "A3 landscape, no views");
    assert!(s.studio_variables_catalog.iter().all(|(id, _)| *id != drawing_tab), "not a Part Studio");

    // Sheet + views.
    let sheet = DrawingSheet { size: SheetSize::A2, orientation: SheetOrientation::Portrait };
    call(&mut engine, &mut t, ClientRequest::SetDrawingSheet { sheet });
    let front = view(DrawingViewSource::Part { tab_id: PART_TAB, part_id }, DrawingViewDirection::Front, 0.5, [100.0, 150.0]);
    let s = call(&mut engine, &mut t, ClientRequest::UpsertDrawingView { view: front });
    let mut front = s.drawing.as_ref().unwrap().views[0].clone();
    assert_ne!(front.id, 0, "id allocated");
    let iso = view(DrawingViewSource::Assembly { tab_id: ASSY_TAB }, DrawingViewDirection::Iso, 2.0, [300.0, 400.0]);
    call(&mut engine, &mut t, ClientRequest::UpsertDrawingView { view: iso });
    let top = view(DrawingViewSource::Part { tab_id: PART_TAB, part_id }, DrawingViewDirection::Top, 1.0, [100.0, 400.0]);
    let s = call(&mut engine, &mut t, ClientRequest::UpsertDrawingView { view: top });
    let top_id = s.drawing.as_ref().unwrap().views[2].id;
    front.position_mm = [120.0, 160.0];
    call(&mut engine, &mut t, ClientRequest::UpsertDrawingView { view: front.clone() });
    let s = call(&mut engine, &mut t, ClientRequest::DeleteDrawingView { view_id: top_id });
    let d = s.drawing.clone().expect("drawing");
    assert_eq!(d.sheet, sheet);
    assert_eq!(d.views.len(), 2);
    assert_eq!(d.views[0], front, "moved in place");
    assert_eq!(
        (d.views[1].source, d.views[1].direction, d.views[1].scale, d.views[1].position_mm),
        (DrawingViewSource::Assembly { tab_id: ASSY_TAB }, DrawingViewDirection::Iso, 2.0, [300.0, 400.0])
    );

    // Bad requests are refused.
    let bad_src = view(DrawingViewSource::Part { tab_id: ASSY_TAB, part_id }, DrawingViewDirection::Front, 1.0, [0.0; 2]);
    assert!(expect_error(&mut engine, drawing_tab, ClientRequest::UpsertDrawingView { view: bad_src }).contains("not a Part Studio"));
    let bad_asm = view(DrawingViewSource::Assembly { tab_id: drawing_tab }, DrawingViewDirection::Front, 1.0, [0.0; 2]);
    assert!(expect_error(&mut engine, drawing_tab, ClientRequest::UpsertDrawingView { view: bad_asm }).contains("not an Assembly"));
    let bad_scale = view(DrawingViewSource::Assembly { tab_id: ASSY_TAB }, DrawingViewDirection::Front, 0.0, [0.0; 2]);
    expect_error(&mut engine, drawing_tab, ClientRequest::UpsertDrawingView { view: bad_scale });
    let bad_sheet = DrawingSheet { size: SheetSize::Custom { width_mm: -1.0, height_mm: 10.0 }, orientation: SheetOrientation::Landscape };
    expect_error(&mut engine, drawing_tab, ClientRequest::SetDrawingSheet { sheet: bad_sheet });
    assert!(expect_error(&mut engine, PART_TAB, ClientRequest::SetDrawingSheet { sheet }).contains("not a Drawing"));
    expect_error(&mut engine, drawing_tab, ClientRequest::DeleteDrawingView { view_id: top_id });

    // Undo restores the deleted view.
    let s = call(&mut engine, &mut t, ClientRequest::Undo);
    assert_eq!(s.drawing.as_ref().unwrap().views.len(), 3);
    let s = call(&mut engine, &mut t, ClientRequest::Redo);
    assert_eq!(s.drawing.as_ref().unwrap(), &d);

    // Saved tab: kind + drawing; bincode / JSON round trips; vault write / read; reload.
    let state = engine.to_document_state();
    let saved = state.tabs.iter().find(|x| x.id == drawing_tab).expect("saved").clone();
    assert_eq!((saved.kind, saved.drawing.as_ref()), (StudioTabKind::Drawing, Some(&d)));
    assert!(saved.features.is_empty());
    let bin: SavedStudioTab = bincode::deserialize(&bincode::serialize(&saved).unwrap()).unwrap();
    assert_eq!((bin.kind, bin.drawing), (StudioTabKind::Drawing, Some(d.clone())));
    let json: DocumentState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(json.tabs.iter().find(|x| x.id == drawing_tab).and_then(|x| x.drawing.clone()), Some(d.clone()));
    let vault = Vault::open_in_memory().expect("vault");
    let back = vault.read_tree(&vault.write_state(&state).expect("write")).expect("read");
    let vt = back.tabs.iter().find(|x| x.id == drawing_tab).expect("tab in vault");
    assert_eq!((vt.kind, vt.drawing.clone()), (StudioTabKind::Drawing, Some(d.clone())));

    let mut reloaded = ServerEngine::default();
    reloaded.load_document_state(&back);
    let mut rt = drawing_tab;
    let s = call(&mut reloaded, &mut rt, ClientRequest::SelectTab { tab_id: drawing_tab });
    assert_eq!(s.drawing, Some(d));
    assert_eq!(s.tabs.iter().find(|x| x.id == drawing_tab).map(|x| x.kind), Some(StudioTabKind::Drawing));
    let kinds: Vec<StudioTabKind> = s.tabs.iter().map(|x| x.kind).collect();
    assert_eq!(kinds, vec![StudioTabKind::PartStudio, StudioTabKind::Assembly, StudioTabKind::Drawing]);
}
