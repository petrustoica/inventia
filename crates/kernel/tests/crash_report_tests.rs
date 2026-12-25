//! A crash inside native code leaves a report. The crash happens in a second process: this
//! test program, started again.

use std::process::Command;

const DIR: &str = "INVENTIA_TEST_CRASH_DIR";

#[test]
fn crash_when_asked() {
    let Some(dir) = std::env::var_os(DIR) else { return };
    inventia_kernel::work::write_crash_dumps(std::path::Path::new(&dir));
    std::sync::Arc::new(inventia_kernel::work::Work::default()).run(|| {
        inventia_kernel::work::report("Fillet 7");
        // A null pointer, as a bug in native code would use it.
        unsafe { std::ptr::null_mut::<u8>().add(8).write_volatile(1) };
    });
}

#[test]
fn a_native_crash_says_what_was_computed() {
    let dir = std::env::temp_dir().join(format!("inventia-crash-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_when_asked", "--test-threads", "1"])
        .env(DIR, &dir)
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
    let text = std::fs::read_to_string(dir.join("server-crashes.log")).expect("a report");
    assert!(text.contains("CRASH") && text.contains("Fillet 7"), "{text}");
    if cfg!(windows) {
        assert!(text.contains("0xC0000005"), "{text}");
        assert!(std::fs::read_dir(&dir).unwrap().any(|f| f.unwrap().path().extension().is_some_and(|e| e == "dmp")));
    }
    let _ = std::fs::remove_dir_all(dir);
}
