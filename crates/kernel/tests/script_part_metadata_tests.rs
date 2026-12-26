//! Python custom scripts set part name, appearance (RGBA / transparency) and material
//! density; the rebuilt `PartBody` values in `KernelRebuildOutput` carry them.
//! Skips gracefully when no Python 3 interpreter is available.

use std::collections::HashMap;

use inventia_kernel::{CadKernel, OcctKernel, PartOverrides};
use inventia_math::DatumPlane;
use inventia_protocol::{CustomScriptData, ExtrudeMode, FeatureNode, PartMaterial, SketchPlaneRef};
use inventia_script::runner;

fn python() -> bool {
    let ok = runner::find_python().is_some();
    if !ok {
        eprintln!("SKIPPED: no Python 3 interpreter (set INVENTIA_PYTHON)");
    }
    ok
}

const SCRIPT: &str = r#"
import inventia_py as cad
plate = cad.extrude(cad.Sketch().rect([0, 0], [40, 20]), 5)
cad.set_name(plate, "Base Plate")
cad.set_appearance(plate, (0.1, 0.2, 0.9, 0.5))
cad.set_material(plate, "Steel", 7.85, 210000.0, 0.3, 235.0, 360.0)
peg = cad.extrude(cad.Sketch().circle([100, 0], 4), 12).set_name("Peg").set_appearance((1.0, 0.5, 0.0))
plain = cad.extrude(cad.Sketch().rect([-60, 0], [-50, 10]), 3)
"#;

fn script_feature(mode: ExtrudeMode) -> FeatureNode {
    inventia_script::runner::trust_script(SCRIPT);
    FeatureNode::CustomScript(CustomScriptData {
        id: 1,
        name: "meta".into(),
        script_uuid: "custom-meta".into(),
        script_name: "meta".into(),
        script_py: SCRIPT.into(),
        param_values: Vec::new(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode,
        target_parts: Vec::new(),
        merge_all: true,
    })
}

fn density(p: &inventia_protocol::PartBody) -> f64 {
    p.material.as_ref().expect("material").density_g_cm3
}

#[test]
fn script_sets_part_name_appearance_and_material() {
    if !python() {
        return;
    }
    let mut kernel = OcctKernel::default();
    let mut features = vec![script_feature(ExtrudeMode::New)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("script rebuild");
    assert_eq!(out.parts.len(), 3, "{:?}", out.parts.iter().map(|p| &p.name).collect::<Vec<_>>());

    let plate = out.parts.iter().find(|p| p.name == "Base Plate").expect("plate named by script");
    assert_eq!(plate.color_rgba, [0.1, 0.2, 0.9, 0.5]);
    assert!(plate.transparent, "alpha < 1 makes the part transparent");
    assert_eq!(density(plate), 7.85);
    assert!((plate.mass_props.volume_mm3 - 40.0 * 20.0 * 5.0).abs() < 1e-3);

    let peg = out.parts.iter().find(|p| p.name == "Peg").expect("peg named by script");
    assert_eq!(peg.color_rgba, [1.0, 0.5, 0.0, 1.0]);
    assert!(!peg.transparent);
    assert_eq!(peg.material, None, "material not set by the script");

    let plain = out.parts.iter().find(|p| p.name != "Peg" && p.name != "Base Plate").expect("unnamed part");
    assert_eq!(plain.name, format!("Part {}", plain.part_id), "no metadata keeps the default name");
    assert!(!plain.transparent);
    assert_eq!(plain.material, None);
}

#[test]
fn user_overrides_win_over_script_metadata() {
    if !python() {
        return;
    }
    let mut kernel = OcctKernel::default();
    let mut features = vec![script_feature(ExtrudeMode::New)];
    let first = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("script rebuild");
    let plate_id = first.parts.iter().find(|p| p.name == "Base Plate").unwrap().part_id;

    let vis = HashMap::new();
    let colors = HashMap::from([(plate_id, [0.0f32, 1.0, 0.0, 1.0])]);
    let materials = HashMap::from([(plate_id, PartMaterial { density_g_cm3: 1.2, ..PartMaterial::aluminum_6061() })]);
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::new(&vis, &colors, &materials)).unwrap();
    let plate = out.parts.iter().find(|p| p.part_id == plate_id).unwrap();
    assert_eq!(plate.name, "Base Plate");
    assert_eq!(plate.color_rgba, [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(density(plate), 1.2);
}

#[test]
fn pattern_copies_inherit_metadata() {
    if !python() {
        return;
    }
    let script = r#"
import inventia_py as cad
b = cad.extrude(cad.Sketch().rect([0, 0], [5, 5]), 5)
cad.set_name(b, "Block")
cad.set_material(b, "Bronze", 8.9, 100000.0, 0.34, 200.0, 300.0)
cad.pattern_linear([b], [1, 0, 0], 20, 3)
"#;
    inventia_script::runner::trust_script(script);
    let mut features = vec![FeatureNode::CustomScript(CustomScriptData {
        id: 1,
        name: "pat".into(),
        script_uuid: "custom-pat".into(),
        script_name: "pat".into(),
        script_py: script.into(),
        param_values: Vec::new(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    })];
    let out = OcctKernel::default().rebuild(&mut features, None, None, &PartOverrides::default()).unwrap();
    assert_eq!(out.parts.len(), 3);
    assert!(out.parts.iter().all(|p| p.name == "Block" && density(p) == 8.9), "{:?}",
        out.parts.iter().map(|p| (&p.name, density(p))).collect::<Vec<_>>());
}

#[test]
fn invalid_metadata_is_a_script_error() {
    if !python() {
        return;
    }
    let script = r#"
import inventia_py as cad
b = cad.extrude(cad.Sketch().rect([0, 0], [5, 5]), 5)
cad.set_appearance(b, (255, 0, 0))
"#;
    inventia_script::runner::trust_script(script);
    let mut features = vec![FeatureNode::CustomScript(CustomScriptData {
        id: 1,
        name: "bad".into(),
        script_uuid: "custom-bad".into(),
        script_name: "bad".into(),
        script_py: script.into(),
        param_values: Vec::new(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    })];
    let err = OcctKernel::default().rebuild(&mut features, None, None, &PartOverrides::default()).err().expect("must fail");
    assert!(err.to_string().contains("0..1"), "{err}");
}
