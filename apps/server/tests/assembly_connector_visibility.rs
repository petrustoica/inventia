//! Hiding a mate reference of a referenced Part Studio from an Assembly is display state
//! of that assembly only (snapshot + saved tab data); the Part Studio definition and other
//! assemblies are not affected.

use inventia_math::MateFrame;
use inventia_protocol::{AssemblyInstance, ClientRequest, DocumentSnapshot, MateReferenceDef, ServerResponse, StudioTabId};
use inventia_server::ServerEngine;
use inventia_vault::Vault;

const PART_TAB: StudioTabId = 1;
const ASSY_TAB: StudioTabId = 2;

fn call(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> Box<DocumentSnapshot> {
    let mut t = tab;
    match engine.handle_client_request(1, &mut t, req, 1).0 {
        ServerResponse::Snapshot(s) => s,
        ServerResponse::Error { message } => panic!("unexpected error: {message}"),
        _ => panic!("expected a snapshot"),
    }
}

/// The connector `id` as the assembly snapshot lists it (catalog part of the instance).
fn catalog_connector(s: &DocumentSnapshot, id: u64) -> MateReferenceDef {
    s.part_catalog
        .iter()
        .flat_map(|e| e.part.mate_references.iter())
        .find(|m| m.id == id)
        .cloned()
        .expect("connector listed in the assembly catalog")
}

fn instance(source_part_id: u32) -> AssemblyInstance {
    AssemblyInstance {
        instance_id: 0,
        name: "Bracket <1>".into(),
        source_tab_id: PART_TAB,
        source_part_id,
        translation_mm: [0.0; 3],
        rotation_deg: [0.0; 3],
        visible: true,
        external_doc_path: None,
        config_overrides: vec![],
        grounded: true,
        source_version_tag: None,
        sub: None,
    }
}

#[test]
fn hiding_a_part_studio_connector_in_an_assembly_is_assembly_only_state() {
    let mut engine = ServerEngine::default();
    engine.load_demo_bracket_in_tab(PART_TAB);
    let s = call(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    let part_id = s.parts[0].part_id;
    let frame = MateFrame::new([-33.0, 2.5, 40.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let s = call(
        &mut engine,
        PART_TAB,
        ClientRequest::UpsertMateReference { connector: MateReferenceDef::new(0, "Boss MC".into(), part_id, frame) },
    );
    let mc_id = s.mate_references.iter().find(|m| m.name == "Boss MC").expect("connector created").id;

    call(&mut engine, ASSY_TAB, ClientRequest::UpsertAssemblyInstance { instance: instance(part_id) });
    let s = call(&mut engine, ASSY_TAB, ClientRequest::GetSnapshot);
    assert!(s.is_assembly);
    let shown = catalog_connector(&s, mc_id);
    assert!(shown.visible && s.hidden_connector_ids.is_empty());

    // Hide it from the assembly (the client sends the upsert to the ACTIVE assembly tab).
    let hidden = MateReferenceDef { visible: false, ..shown.clone() };
    let s = call(&mut engine, ASSY_TAB, ClientRequest::UpsertMateReference { connector: hidden.clone() });
    assert_eq!(s.hidden_connector_ids, vec![mc_id], "assembly-level display state");
    assert!(!catalog_connector(&s, mc_id).visible, "the assembly snapshot reports it hidden");
    assert!(s.mate_references.iter().all(|m| m.id != mc_id), "no copy is added to the assembly");
    assert!(s.can_undo);

    // The Part Studio definition is unchanged.
    let ps = call(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    let def = ps.mate_references.iter().find(|m| m.id == mc_id).expect("source connector");
    assert!(def.visible, "MateReferenceDef::visible of the Part Studio is unchanged");
    assert!(ps.hidden_connector_ids.is_empty());

    // Saved with the assembly tab and through a vault write / read.
    let state = engine.to_document_state();
    let saved = state.tabs.iter().find(|t| t.id == ASSY_TAB).expect("assembly tab saved");
    assert_eq!(saved.hidden_connectors, vec![mc_id]);
    let saved_ps = state.tabs.iter().find(|t| t.id == PART_TAB).expect("part studio saved");
    assert!(saved_ps.mate_references.iter().find(|m| m.id == mc_id).is_some_and(|m| m.visible));
    let vault = Vault::open_in_memory().expect("vault");
    let tree = vault.write_state(&state).expect("write state");
    let back = vault.read_tree(&tree).expect("read tree");
    assert_eq!(back.tabs.iter().find(|t| t.id == ASSY_TAB).map(|t| t.hidden_connectors.clone()), Some(vec![mc_id]));
    let mut reloaded = ServerEngine::default();
    reloaded.load_document_state(&back);
    let s = call(&mut reloaded, ASSY_TAB, ClientRequest::GetSnapshot);
    assert_eq!(s.hidden_connector_ids, vec![mc_id]);
    assert!(!catalog_connector(&s, mc_id).visible, "still hidden after reload");

    // Hiding twice changes nothing; showing it again clears the state; undo restores it.
    let mut t = ASSY_TAB;
    let (_, changed) =
        engine.handle_client_request(1, &mut t, ClientRequest::UpsertMateReference { connector: hidden }, 1);
    assert!(!changed, "already hidden: no mutation");
    let s = call(&mut engine, ASSY_TAB, ClientRequest::UpsertMateReference { connector: shown });
    assert!(s.hidden_connector_ids.is_empty());
    assert!(catalog_connector(&s, mc_id).visible);
    let s = call(&mut engine, ASSY_TAB, ClientRequest::Undo);
    assert_eq!(s.hidden_connector_ids, vec![mc_id], "undo restores the hidden state");
}
