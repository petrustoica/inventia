//! `runner::disable_python` (web gateway sandbox): every run is refused without
//! starting Python. Own test binary: the switch is process-wide.

use inventia_script::runner::{self, ScriptError};

#[test]
fn scripts_are_refused_once_python_is_disabled() {
    assert!(!runner::python_disabled());
    runner::disable_python();
    assert!(runner::python_disabled());
    match runner::run_script("import os\nos.system('echo pwned')", &[]) {
        Err(ScriptError::PythonNotFound(why)) => assert!(why.contains("disabled on this server"), "{why}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}
