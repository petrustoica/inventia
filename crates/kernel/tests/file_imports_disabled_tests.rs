//! `disable_file_imports` (web gateway sandbox): an `ImportStep` feature fails instead
//! of reading its path. Own test binary: the switch is process-wide.

use inventia_kernel::{CadKernel, OcctKernel, PartOverrides, disable_file_imports};
use inventia_protocol::{FeatureNode, ImportStepData};

#[test]
fn import_step_features_fail_once_file_imports_are_disabled() {
    let path = std::env::temp_dir().join(format!("inventia-no-import-{}.step", std::process::id()));
    std::fs::write(&path, b"ISO-10303-21;").unwrap();
    disable_file_imports();
    let mut kernel = OcctKernel::default();
    let mut features =
        vec![FeatureNode::ImportStep(ImportStepData { id: 1, name: "Server file".into(), path: path.to_string_lossy().into_owned() })];
    let err = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).err().expect("import refused");
    assert!(err.to_string().contains("disabled on this server"), "{err}");
    let _ = std::fs::remove_file(&path);
}
