use std::io::Write;

use inventia_log::{MAX_FILE_BYTES, OLD_FILES, RotatingFile, Setup, recent, start};

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("inventia-log-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn a_full_file_is_renamed_and_only_a_few_are_kept() {
    let d = dir("full");
    let mut f = RotatingFile::open(&d.join("server.log"), 100).unwrap();
    for i in 0..40 {
        f.write_all(format!("line {i:03} {}\n", "x".repeat(50)).as_bytes()).unwrap();
    }
    let mut names: Vec<String> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names.len(), OLD_FILES + 1, "{names:?}");
    assert!(std::fs::read_to_string(d.join("server.log")).unwrap().contains("line 039"));
    assert!(recent(&d, 1000).contains("line 039") && !recent(&d, 1000).contains("server.1.log"));
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn a_crash_and_an_unfinished_run_are_reported() {
    let d = dir("crash");
    std::fs::create_dir_all(&d).unwrap();
    // Left by a run that was killed: nobody holds it.
    std::fs::write(d.join("client-999999.running"), "").unwrap();
    let run = start(Setup { name: "client", version: "v1", dir: Some(d.clone()), file: None, filter: "info", echo: false }).unwrap();
    let _ = std::thread::Builder::new().name("worker".into()).spawn(|| panic!("no such part")).unwrap().join();
    let text = || std::fs::read_to_string(d.join("client.log")).unwrap();
    assert!(text().contains("process 999999) did not end by itself"), "{}", text());
    assert!(text().contains("CRASH in thread \"worker\"") && text().contains("no such part") && text().contains("files.rs"), "{}", text());
    assert!(!d.join("client-999999.running").exists());
    drop(run);
    assert!(text().contains("Ended normally"));
    assert!(std::fs::read_dir(&d).unwrap().all(|e| !e.unwrap().path().to_string_lossy().ends_with(".running")));
    const { assert!(MAX_FILE_BYTES > 1_000_000) };
    let _ = std::fs::remove_dir_all(d);
}
