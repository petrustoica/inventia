//! Embedded Python sources for the Inventia script runtime.

/// `inventia_fs`: the op-list modeling API (runtime v2).
pub const INVENTIA_FS_PY: &str = include_str!("python/inventia_fs.py");
/// Bootstrap passed to `python -c`; reads the request JSON from stdin.
pub const BOOTSTRAP_PY: &str = include_str!("python/bootstrap.py");

/// Bumped whenever the embedded runtime changes (part of the result-cache key).
pub const RUNTIME_VERSION: u32 = 4;

/// True when a script uses the v2 op-list runtime (imports `inventia_fs`).
pub fn is_v2_script(script: &str) -> bool {
    script.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("import inventia_fs") || t.starts_with("from inventia_fs")
    })
}

/// Reference of the `inventia_fs` API for people and AI agents who write scripts.
pub const SCRIPT_API_MD: &str = include_str!("python/API.md");
