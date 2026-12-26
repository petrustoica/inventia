//! Runner behavior: native `inventia_py` scripts run in real Python and return op lists.
//! Skips gracefully when no Python 3 interpreter is available.

use inventia_script::runner::{self, ScriptError, ScriptOutput};

fn python_available() -> bool {
    let ok = runner::find_python().is_some();
    if !ok {
        eprintln!("SKIPPED: no Python 3 interpreter found (set INVENTIA_PYTHON)");
    }
    ok
}

fn run_trusted(script: &str, params: &[(String, f64)]) -> Result<ScriptOutput, ScriptError> {
    runner::trust_script(script);
    runner::run_script(script, params)
}

fn run_trusted_for(script: &str, params: &[(String, f64)], timeout: std::time::Duration) -> Result<ScriptOutput, ScriptError> {
    runner::trust_script(script);
    runner::run_script_with_timeout(script, params, timeout)
}

/// Only the exact source that was trusted runs: not an unknown one, not an edited one, not
/// even when its result is already cached under other parameters.
#[test]
fn untrusted_and_changed_scripts_do_not_run() {
    let marker = std::env::temp_dir().join(format!("inventia_untrusted_{}", std::process::id()));
    let path = marker.to_string_lossy().replace('\\', "/");
    let script = format!("import inventia_py as cad\nopen('{path}', 'w').write('ran')\ncad.extrude(cad.Sketch().circle([0, 0], 1), 1)\n");
    assert!(!runner::is_trusted(&script));
    assert_eq!(runner::run_script(&script, &[]), Err(ScriptError::Untrusted));
    let hash = runner::script_hash(&script);
    let edited = format!("{script}# changed\n");
    runner::trust_hashes([hash.clone()]);
    assert_eq!(runner::run_script(&edited, &[]), Err(ScriptError::Untrusted));
    assert!(!marker.exists(), "nothing ran");
    assert_eq!(runner::trust_script(&script), hash);
    if python_available() {
        assert!(runner::run_script(&script, &[]).is_ok());
        assert!(marker.exists(), "trusted: it runs");
        let _ = std::fs::remove_file(&marker);
    }
}

#[test]
fn native_inventia_py_script_returns_op_list() {
    if !python_available() {
        return;
    }
    let script = "import inventia_py as cad
r = params.get(\"r\", 1.0)
cad.extrude(cad.Sketch().circle([0, 0], r), depth)
";
    let params = vec![("r".to_string(), 7.5), ("depth".to_string(), 3.0)];
    match run_trusted(script, &params) {
        Ok(ScriptOutput::OpList { ops, .. }) => {
            assert!(!ops.is_empty(), "op list must not be empty");
            let text = serde_json::to_string(&ops).unwrap();
            assert!(text.contains("7.5") && text.contains("3.0"), "params must reach the op list: {text}");
        }
        other => panic!("unexpected run result: {other:?}"),
    }
}

#[test]
fn runner_reports_timeout_output_limit_and_errors() {
    if !python_available() {
        return;
    }
    let r = run_trusted_for("while True:\n    pass\n", &[], std::time::Duration::from_millis(800));
    assert!(matches!(r, Err(ScriptError::Timeout(_))), "{r:?}");
    // v1 `{"loops", "depth_mm"}` output is not geometry any more.
    let v1 = "import json\nprint(json.dumps({'loops': [[[0,0],[w,0],[w,w]]], 'depth_mm': 3}))\n";
    assert!(matches!(run_trusted(v1, &[("w".into(), 7.0)]), Err(ScriptError::NoGeometry(_))));
    // Huge stdout: drained concurrently (no deadlock) and refused, not buffered without bound.
    let flood = "import sys\nchunk = 'x' * (1 << 20)\nfor _ in range(80):\n    sys.__stdout__.write(chunk)\n";
    let r = run_trusted_for(flood, &[], std::time::Duration::from_secs(30));
    assert!(matches!(&r, Err(ScriptError::Protocol(m)) if m.contains("exceeds")), "{r:?}");
    match run_trusted("x = 1 / 0\n", &[]) {
        Err(e @ ScriptError::Python { .. }) => assert!(e.to_string().contains("ZeroDivisionError"), "{e}"),
        other => panic!("{other:?}"),
    }
}

fn meta_ops(script: &str) -> Result<Vec<serde_json::Value>, ScriptError> {
    match run_trusted(script, &[])? {
        ScriptOutput::OpList { ops, .. } => Ok(ops.into_iter().filter(|o| o["op"] == "meta").collect()),
    }
}

#[test]
fn set_material_takes_a_full_material_and_not_a_density() {
    if !python_available() {
        return;
    }
    let full = "import inventia_py as cad
b = cad.extrude(cad.Sketch().rect([0, 0], [10, 10]), 5)
cad.set_material(b, \"Unobtainium\", 3.5, 1000.0, 0.25, 50.0, 60.0)
";
    let ops = meta_ops(full).expect("full material runs");
    assert_eq!(ops.len(), 1, "{ops:?}");
    assert_eq!(
        ops[0]["material"],
        serde_json::json!({"name": "Unobtainium", "density_g_cm3": 3.5, "youngs_modulus_mpa": 1000.0,
            "poisson_ratio": 0.25, "yield_strength_mpa": 50.0, "ultimate_strength_mpa": 60.0})
    );
    assert!(ops[0].get("density").is_none(), "no density-only field: {:?}", ops[0]);

    // Chained form on a Body.
    let chained = "import inventia_py as cad
cad.extrude(cad.Sketch().rect([0, 0], [10, 10]), 5).set_material(\"M\", 2.0, 500.0, 0.3, 40.0)
";
    let ops = meta_ops(chained).expect("chained runs");
    assert_eq!(ops[0]["material"]["ultimate_strength_mpa"], 40.0, "ultimate defaults to the yield: {:?}", ops[0]);

    // The density-only form is gone.
    let old = "import inventia_py as cad
b = cad.extrude(cad.Sketch().rect([0, 0], [10, 10]), 5)
cad.set_material(b, 7.85)
";
    assert!(matches!(meta_ops(old), Err(ScriptError::Python { .. })));
    // Invalid values are refused.
    let bad = "import inventia_py as cad
b = cad.extrude(cad.Sketch().rect([0, 0], [10, 10]), 5)
cad.set_material(b, \"X\", 3.0, 1000.0, 0.7, 50.0)
";
    assert!(matches!(meta_ops(bad), Err(ScriptError::Python { .. })));
}
