//! End-to-end: native `inventia_py` Python script -> op-list (real Python) -> OCCT solids.
//! Skips gracefully when no Python 3 interpreter is available.

use std::collections::HashMap;

use inventia_script::runner;
use inventia_kernel::occt_ffi::OcctShape;
use inventia_kernel::solid_ops::build_custom_script_tool_shapes;
use inventia_math::DatumPlane;
use inventia_protocol::{ExtrudeMode, CustomScriptData, SketchPlaneRef};

fn python() -> bool {
    let ok = runner::find_python().is_some();
    if !ok {
        eprintln!("SKIPPED: no Python 3 interpreter (set INVENTIA_PYTHON)");
    }
    ok
}

fn volume_and_bounds(shapes: &[OcctShape]) -> (f64, [f32; 3], [f32; 3]) {
    let mut v = 0.0;
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for s in shapes {
        v += s.compute_mass_props().unwrap().volume_mm3;
        let mesh = s.tessellate(0.05, 0.3).unwrap();
        for p in &mesh.positions_mm {
            for i in 0..3 {
                lo[i] = lo[i].min(p[i]);
                hi[i] = hi[i].max(p[i]);
            }
        }
    }
    (v, lo, hi)
}

#[test]
fn inventia_py_api_ops_build() {
    if !python() {
        return;
    }
    let script = r#"
import math
import inventia_py as cad
r = params.get("r", 10.0)
sk = cad.Sketch().circle([0, 0], r).circle([0, 0], r / 2)
hub = cad.extrude(sk, 8)
arm = cad.extrude(cad.Sketch().center_rect([r * 2, 0], r * 2, 4), 4)
cad.pattern_circular([arm], [0, 0, 0], [0, 0, 1], 4, merge=True)
cad.union(hub, arm)
ring = cad.revolve(cad.Sketch(cad.PLANE_XZ).rect([r * 3, 0], [r * 3 + 2, 2]), [0, 0, 0], [0, 0, 1], math.pi, start_angle=-math.pi / 2)
cad.translate(ring, [0, 0, 10])
cad.fillet(hub, 0.5, cad.edges_in_plane([0, 0, 8], [0, 0, 1]))
"#;
    runner::trust_script(script);
    let custom = CustomScriptData {
        id: 3,
        name: "api".into(),
        script_uuid: "custom-api".into(),
        script_name: "api".into(),
        script_py: script.into(),
        param_values: vec![("r".into(), 10.0)],
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let shapes = build_custom_script_tool_shapes(&custom, &HashMap::new()).expect("api build");
    assert_eq!(shapes.len(), 2, "hub+arms and the half ring");
    let (_, lo, hi) = volume_and_bounds(&shapes);
    assert!(hi[0] > 31.9 && hi[0] < 32.1 && (hi[2] - 12.0).abs() < 1e-3, "{lo:?} {hi:?}");
}

/// The reference that people and AI agents write scripts from: its examples build, and it
/// names every function of the module.
#[test]
fn the_script_reference_is_complete_and_its_examples_build() {
    let reference = inventia_script::runtime::SCRIPT_API_MD;
    let source = inventia_script::runtime::INVENTIA_PY;
    let exported = source.split("__all__ = [").nth(1).and_then(|s| s.split(']').next()).expect("__all__");
    for name in exported.split('"').skip(1).step_by(2) {
        assert!(reference.contains(name), "{name} is missing in API.md");
    }
    if !python() {
        return;
    }
    let mut built = Vec::new();
    for block in reference.split("```python\n").skip(1) {
        let script = block.split("```").next().unwrap_or_default();
        runner::trust_script(script);
        let custom = CustomScriptData {
            id: 1,
            name: "example".into(),
            script_uuid: "example".into(),
            script_name: "example".into(),
            script_py: script.into(),
            param_values: Vec::new(),
            plane: SketchPlaneRef::Datum(DatumPlane::Top),
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
        };
        let shapes = build_custom_script_tool_shapes(&custom, &HashMap::new()).unwrap_or_else(|e| panic!("{e}\n{script}"));
        assert_eq!(shapes.len(), 1, "{script}");
        built.push(volume_and_bounds(&shapes));
    }
    let [plate, gear, hub] = built.as_slice() else { panic!("three examples expected") };
    let near = |a: f64, b: f64, tol: f64| assert!((a - b).abs() < tol, "{a} is not {b}");
    // 80 x 50 x 6 less four holes and four rounded corners.
    near(plate.0, 6.0 * (4000.0 - 4.0 * std::f64::consts::PI * 6.25 - (4.0 - std::f64::consts::PI) * 16.0), 1.0);
    // Module 2, 20 teeth: 44 mm over the tips; about the area of the pitch circle.
    near(f64::from(gear.2[0] - gear.1[0]), 44.0, 0.1);
    near(gear.0 / 10.0, std::f64::consts::PI * (400.0 - 16.0), 70.0);
    near(hub.0, std::f64::consts::PI * (900.0 * 6.0 + 144.0 * 19.0 - 6.0 * 6.25 * 6.0), 1.0);
}
