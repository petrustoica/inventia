//! A Python custom script's part name, appearance and material reach the client-facing
//! `DocumentSnapshot`, and later user edits still override them.
//! Skips gracefully when no Python 3 interpreter is available.

use inventia_math::DatumPlane;
use inventia_protocol::{ClientRequest, CustomScriptData, ExtrudeMode, FeatureNode, ServerResponse, SketchPlaneRef};
use inventia_script::runner;
use inventia_server::ServerEngine;

const SCRIPT: &str = r#"
import inventia_py as cad
plate = cad.extrude(cad.Sketch().rect([0, 0], [40, 20]), 5)
plate.set_name("Script Plate").set_appearance((0.2, 0.4, 0.6, 0.25)).set_material("Foam", 1.05, 500.0, 0.3, 20.0, 25.0)
"#;

fn snapshot(resp: ServerResponse) -> Box<inventia_protocol::DocumentSnapshot> {
    match resp {
        ServerResponse::Snapshot(s) => s,
        _ => panic!("expected a snapshot"),
    }
}

#[test]
fn script_part_metadata_reaches_document_snapshot() {
    if runner::find_python().is_none() {
        eprintln!("SKIPPED: no Python 3 interpreter (set INVENTIA_PYTHON)");
        return;
    }
    let mut engine = ServerEngine::default();
    let feature = FeatureNode::CustomScript(CustomScriptData {
        id: 0,
        name: "Plate script".into(),
        script_uuid: "custom-plate".into(),
        script_name: "plate".into(),
        script_py: SCRIPT.into(),
        param_values: Vec::new(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    });
    // A script nobody approved is listed as untrusted and does not run.
    let snap = snapshot(engine.handle_request(ClientRequest::UpsertFeature { feature }));
    assert!(snap.parts.is_empty());
    assert!(snap.last_error.as_ref().is_some_and(|e| e.contains("not trusted")), "{:?}", snap.last_error);
    assert_eq!(snap.untrusted_scripts, vec![snap.features[0].id()]);
    // Trusting another source changes nothing; trusting this one runs it.
    let snap = snapshot(engine.handle_request(ClientRequest::TrustScript { script_py: format!("{SCRIPT}#") }));
    assert_eq!((snap.parts.len(), snap.untrusted_scripts.len()), (0, 1));
    let snap = snapshot(engine.handle_request(ClientRequest::TrustScript { script_py: SCRIPT.into() }));
    assert!(snap.untrusted_scripts.is_empty());
    assert_eq!(snap.last_error, None);
    assert_eq!(snap.parts.len(), 1);
    let part = &snap.parts[0];
    assert_eq!(part.name, "Script Plate");
    assert_eq!(part.color_rgba, [0.2, 0.4, 0.6, 0.25]);
    assert!(part.transparent);
    assert_eq!(part.material.as_ref().map(|m| m.density_g_cm3), Some(1.05));

    // User edits made in Inventia win over the script's values.
    let pid = part.part_id;
    engine.handle_request(ClientRequest::RenamePart { part_id: pid, name: "Mine".into() });
    engine.handle_request(ClientRequest::SetPartTransparency { part_ids: vec![pid], transparent: false });
    engine.handle_request(ClientRequest::SetPartMaterial {
        part_ids: vec![pid],
        material: Some(inventia_protocol::PartMaterial { density_g_cm3: 7.0, ..inventia_protocol::PartMaterial::steel() }),
    });
    let snap = engine.snapshot();
    let part = snap.parts.iter().find(|p| p.part_id == pid).unwrap();
    assert_eq!(part.name, "Mine");
    assert!(!part.transparent);
    assert_eq!(part.material.as_ref().map(|m| m.density_g_cm3), Some(7.0));
}
