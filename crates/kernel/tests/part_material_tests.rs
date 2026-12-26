//! The part material is kernel part metadata. A rebuilt `PartBody` carries the user's
//! material override, else the material its custom script set, else the default (Aluminum 6061);
//! mass follows from the geometric mass properties and the material density.
//! Script cases skip gracefully when no Python 3 interpreter is available.

use std::collections::HashMap;

use inventia_kernel::{CadKernel, KernelRebuildOutput, OcctKernel, PartOverrides, refresh_sketch_loops};
use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::{
    CustomScriptData, ExtrudeData, ExtrudeMode, FeatureNode, PartId, PartMaterial, SketchData,
    SketchPlaneRef, SketchSegment,
};
use inventia_script::runner;

fn python() -> bool {
    let ok = runner::find_python().is_some();
    if !ok {
        eprintln!("SKIPPED: no Python 3 interpreter (set INVENTIA_PYTHON)");
    }
    ok
}

/// 20 x 10 x 5 mm block (volume 1000 mm^3) as part 1.
fn block() -> Vec<FeatureNode> {
    let mut s = SketchData::new(1, "Sketch 1".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(0.0, 0.0), DVec2::new(20.0, 0.0), DVec2::new(20.0, 10.0), DVec2::new(0.0, 10.0)];
    s.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    refresh_sketch_loops(&mut s);
    vec![
        FeatureNode::Sketch(s),
        FeatureNode::Extrude(ExtrudeData {
            id: 2,
            name: "Extrude 2".into(),
            sketch_id: 1,
            selected_regions: Vec::new(),
            selected_faces: Vec::new(),
            depth_mm: 5.0,
            depth_expr: None,
            offset_mm: 0.0,
            offset_expr: None,
            symmetric: false,
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
        }),
    ]
}

fn rebuild(features: &mut [FeatureNode], materials: &HashMap<PartId, PartMaterial>) -> KernelRebuildOutput {
    let (vis, colors) = (HashMap::new(), HashMap::new());
    OcctKernel::default()
        .rebuild(features, None, None, &PartOverrides::new(&vis, &colors, materials))
        .expect("rebuild")
}

/// Mass in grams from the part's metadata: geometric volume (mm^3) x material density (g/cm^3).
fn mass_g(part: &inventia_protocol::PartBody) -> f64 {
    part.mass_props.volume_mm3 * 1e-3 * part.material.as_ref().map_or(0.0, |m| m.density_g_cm3)
}

#[test]
fn part_without_override_or_script_has_no_material() {
    let out = rebuild(&mut block(), &HashMap::new());
    let part = &out.parts[0];
    assert_eq!(part.material, None);
    assert!((part.mass_props.volume_mm3 - 1000.0).abs() < 1e-6);
}

#[test]
fn override_material_is_reported_whole_and_drives_mass() {
    let first = rebuild(&mut block(), &HashMap::new());
    let id = first.parts[0].part_id;
    let materials = HashMap::from([(id, PartMaterial::steel())]);
    let out = rebuild(&mut block(), &materials);
    let part = &out.parts[0];
    assert_eq!(part.material, Some(PartMaterial::steel()), "name and every constant come from the override");
    assert!((mass_g(part) - 7.85).abs() < 1e-6, "mass {}", mass_g(part));
}

fn script(body: &str) -> Vec<FeatureNode> {
    let script_py = format!("import inventia_py as cad\nb = cad.extrude(cad.Sketch().rect([0, 0], [20, 10]), 5)\n{body}\n");
    inventia_script::runner::trust_script(&script_py);
    vec![FeatureNode::CustomScript(CustomScriptData {
        id: 1,
        name: "mat".into(),
        script_uuid: "custom-mat".into(),
        script_name: "mat".into(),
        script_py,
        param_values: Vec::new(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    })]
}

#[test]
fn script_set_library_material_is_used_unless_overridden() {
    if !python() {
        return;
    }
    // The `inventia_py` runtime has no whole-material setter yet: record the `meta` op directly.
    let mut features = script(r#"cad._record({"op": "meta", "body": b.id, "material": "Stainless Steel 316"})"#);
    let out = rebuild(&mut features, &HashMap::new());
    let part = &out.parts[0];
    let expected = PartMaterial::library_material("Stainless Steel 316").unwrap();
    assert_eq!(part.material, Some(expected));
    assert!((mass_g(part) - 8.0).abs() < 1e-6, "mass {}", mass_g(part));

    let materials = HashMap::from([(part.part_id, PartMaterial::abs())]);
    let out = rebuild(&mut features, &materials);
    assert_eq!(out.parts[0].material, Some(PartMaterial::abs()), "the user's override wins over the script");
}

#[test]
fn script_set_custom_material_object_and_density() {
    if !python() {
        return;
    }
    let mut features = script(
        r#"cad._record({"op": "meta", "body": b.id, "material": {"name": "Unobtainium", "density_g_cm3": 3.5, "youngs_modulus_mpa": 1000.0, "poisson_ratio": 0.25, "yield_strength_mpa": 50.0, "ultimate_strength_mpa": 60.0}})"#,
    );
    let out = rebuild(&mut features, &HashMap::new());
    let m = out.parts[0].material.as_ref().expect("material");
    assert_eq!((m.name.as_str(), m.density_g_cm3, m.youngs_modulus_mpa, m.poisson_ratio), ("Unobtainium", 3.5, 1000.0, 0.25));

    // A bare density keeps the constants of the material set so far and is named "Custom".
    let mut features = script(
        r#"cad._record({"op": "meta", "body": b.id, "material": "Steel S355"})
cad._record({"op": "meta", "body": b.id, "density": 7.0})"#,
    );
    let out = rebuild(&mut features, &HashMap::new());
    let m = out.parts[0].material.as_ref().expect("material");
    assert_eq!(m, &PartMaterial { name: "Custom".into(), density_g_cm3: 7.0, ..PartMaterial::library_material("Steel S355").unwrap() });
    assert!((mass_g(&out.parts[0]) - 7.0).abs() < 1e-6);
}

#[test]
fn invalid_script_material_is_a_script_error() {
    if !python() {
        return;
    }
    for body in [
        r#"cad._record({"op": "meta", "body": b.id, "material": "Kryptonite"})"#,
        r#"cad._record({"op": "meta", "body": b.id, "material": {"name": "Bad", "density_g_cm3": -1.0, "youngs_modulus_mpa": 1.0, "poisson_ratio": 0.3, "yield_strength_mpa": 1.0, "ultimate_strength_mpa": 2.0}})"#,
    ] {
        let mut features = script(body);
        let (vis, colors, mats) = (HashMap::new(), HashMap::new(), HashMap::new());
        let res = OcctKernel::default().rebuild(&mut features, None, None, &PartOverrides::new(&vis, &colors, &mats));
        let err = res.err().map(|e| e.to_string()).expect("invalid material must fail the script");
        assert!(err.contains("Kryptonite") || err.contains("density"), "{err}");
    }
}
