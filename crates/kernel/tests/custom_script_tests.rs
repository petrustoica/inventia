//! End-to-end: native `inventia_fs` Python script -> op-list (real Python) -> OCCT solids.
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
fn inventia_fs_api_ops_build() {
    if !python() {
        return;
    }
    let script = r#"
import math
import inventia_fs as fs
r = params.get("r", 10.0)
sk = fs.Sketch().circle([0, 0], r).circle([0, 0], r / 2)
hub = fs.extrude(sk, 8)
arm = fs.extrude(fs.Sketch().center_rect([r * 2, 0], r * 2, 4), 4)
fs.pattern_circular([arm], [0, 0, 0], [0, 0, 1], 4, merge=True)
fs.union(hub, arm)
ring = fs.revolve(fs.Sketch(fs.PLANE_XZ).rect([r * 3, 0], [r * 3 + 2, 2]), [0, 0, 0], [0, 0, 1], math.pi, start_angle=-math.pi / 2)
fs.translate(ring, [0, 0, 10])
fs.fillet(hub, 0.5, fs.edges_in_plane([0, 0, 8], [0, 0, 1]))
"#;
    runner::trust_script(script);
    let fs = CustomScriptData {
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
    let shapes = build_custom_script_tool_shapes(&fs, &HashMap::new()).expect("api build");
    assert_eq!(shapes.len(), 2, "hub+arms and the half ring");
    let (_, lo, hi) = volume_and_bounds(&shapes);
    assert!(hi[0] > 31.9 && hi[0] < 32.1 && (hi[2] - 12.0).abs() < 1e-3, "{lo:?} {hi:?}");
}
