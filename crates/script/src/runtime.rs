//! Embedded Python sources for the Inventia script runtime.

/// `inventia_py`: the op-list modeling API (runtime v2).
pub const INVENTIA_PY: &str = include_str!("python/inventia_py.py");
/// Bootstrap passed to `python -c`; reads the request JSON from stdin.
pub const BOOTSTRAP_PY: &str = include_str!("python/bootstrap.py");

/// Bumped whenever the embedded runtime changes (part of the result-cache key).
pub const RUNTIME_VERSION: u32 = 5;

/// True when a script uses the v2 op-list runtime (imports `inventia_py`).
pub fn is_v2_script(script: &str) -> bool {
    script.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("import inventia_py") || t.starts_with("from inventia_py")
    })
}

/// Reference of the `inventia_py` API for people and AI agents who write scripts.
pub const SCRIPT_API_MD: &str = include_str!("python/API.md");
