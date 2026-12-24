//! Runs custom-feature Python scripts in an external interpreter.
//!
//! * Interpreter discovery: `INVENTIA_PYTHON` (a path or a command line such as `py -3`), then
//!   `python`, `python3`, `py -3`; each candidate is probed once for a working Python 3.
//! * Parameters, the script and the runtime modules are sent as one JSON document on stdin.
//! * The run is bounded by a timeout (default 10 s, `INVENTIA_SCRIPT_TIMEOUT_MS` or
//!   [`set_default_timeout`]); the whole process tree is killed when it expires (Windows:
//!   `taskkill /T /F`, so a `py -3` launcher cannot leave its python child running).
//! * stdout / stderr are drained concurrently (no pipe deadlock) and capped at
//!   [`MAX_OUTPUT_BYTES`]; larger output is an error, the excess is discarded.
//! * Only trusted scripts run ([`trust_script`]): a document from someone else carries its own
//!   Python code, and scripts have the full rights of the user.
//! * No shell is involved: the script and parameters travel as JSON on stdin.
//! * Python exceptions are returned as [`ScriptError::Python`] with the message, the script line
//!   and the traceback.
//! * Successful results (and deterministic script errors) are cached by hash(script, params,
//!   runtime version), so rebuilds do not respawn Python when nothing changed.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::runtime;

const RESULT_MARKER: &str = "@@INVENTIA_RESULT@@";
/// Maximum bytes kept from the script's stdout (and, separately, stderr).
pub const MAX_OUTPUT_BYTES: usize = 64 << 20;
const CACHE_CAPACITY: usize = 128;

static DEFAULT_TIMEOUT_MS: AtomicU64 = AtomicU64::new(0);
static PYTHON_DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Refuse every script run of this process from now on ([`ScriptError::PythonNotFound`] with
/// "disabled on this server"): web gateway servers rebuild documents of other accounts and
/// must never run their code. Process-wide and permanent.
pub fn disable_python() {
    PYTHON_DISABLED.store(true, Ordering::Relaxed);
}

/// `true` after [`disable_python`].
pub fn python_disabled() -> bool {
    PYTHON_DISABLED.load(Ordering::Relaxed)
}

fn trusted() -> std::sync::MutexGuard<'static, HashSet<String>> {
    static TRUSTED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    TRUSTED.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Identifies a script's exact source in the trust list; any change gives another hash.
pub fn script_hash(script: &str) -> String {
    blake3::hash(script.as_bytes()).to_hex().to_string()
}

/// Lets this exact source run in this process and returns its hash, for the caller to keep and
/// hand to [`trust_hashes`] next time. Call it only for a script the user wrote or approved.
pub fn trust_script(script: &str) -> String {
    let hash = script_hash(script);
    trusted().insert(hash.clone());
    hash
}

/// Restores hashes returned by [`trust_script`] earlier.
pub fn trust_hashes(hashes: impl IntoIterator<Item = String>) {
    trusted().extend(hashes);
}

pub fn is_trusted(script: &str) -> bool {
    trusted().contains(&script_hash(script))
}

/// Overrides the default script timeout for this process (0 = use env/default).
pub fn set_default_timeout(timeout: Duration) {
    DEFAULT_TIMEOUT_MS.store(timeout.as_millis() as u64, Ordering::Relaxed);
}

pub fn default_timeout() -> Duration {
    let ms = DEFAULT_TIMEOUT_MS.load(Ordering::Relaxed);
    if ms > 0 {
        return Duration::from_millis(ms);
    }
    if let Ok(v) = std::env::var("INVENTIA_SCRIPT_TIMEOUT_MS")
        && let Ok(ms) = v.trim().parse::<u64>()
        && ms > 0
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(10)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptMessage {
    pub level: String,
    pub text: String,
}

/// Parsed output of a successful script run.
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptOutput {
    /// Runtime v2 op-list (see this crate's `README.md`).
    OpList { ops: Vec<serde_json::Value>, messages: Vec<ScriptMessage>, stdout: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScriptError {
    PythonNotFound(String),
    /// The user has not trusted this source ([`trust_script`]); it was not run.
    Untrusted,
    Timeout(Duration),
    Spawn(String),
    /// The script raised an exception.
    Python { kind: String, message: String, py_line: Option<u32>, traceback: String },
    /// The process exited without a well-formed result (crash, `sys.exit`, bad JSON...).
    Protocol(String),
    /// The script ran but produced no op-list.
    NoGeometry(String),
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScriptError::PythonNotFound(s) => write!(f, "Python 3 interpreter not found ({s}); install Python or set INVENTIA_PYTHON"),
            ScriptError::Untrusted => write!(f, "blocked: this Python script is not trusted on this computer; review it and click \"Trust this script\" to run it"),
            ScriptError::Timeout(d) => write!(f, "script timed out after {:.1} s and was stopped", d.as_secs_f64()),
            ScriptError::Spawn(s) => write!(f, "could not start Python: {s}"),
            ScriptError::Python { kind, message, py_line, .. } => {
                let kind = if kind == "FeatureError" { "Feature error" } else { kind.as_str() };
                match py_line {
                    Some(l) => write!(f, "{kind} (script line {l}): {message}"),
                    None => write!(f, "{kind}: {message}"),
                }
            }
            ScriptError::Protocol(s) => write!(f, "script runner error: {s}"),
            ScriptError::NoGeometry(s) => write!(f, "script produced no geometry{s}"),
        }
    }
}

impl std::error::Error for ScriptError {}

// ----------------------------------------------------------------------------- interpreter discovery
fn probe(cmd: &[String]) -> bool {
    let mut c = Command::new(&cmd[0]);
    c.args(&cmd[1..]).arg("-c").arg("import sys; print(sys.version_info[0])");
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    no_window(&mut c);
    let Ok(mut child) = c.spawn() else { return false };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                let mut s = String::new();
                if let Some(mut o) = child.stdout.take() {
                    let _ = o.read_to_string(&mut s);
                }
                return st.success() && s.trim() == "3";
            }
            Ok(None) if start.elapsed() < Duration::from_secs(8) => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

fn candidates() -> Vec<Vec<String>> {
    let mut out = Vec::new();
    if let Ok(v) = std::env::var("INVENTIA_PYTHON") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            if std::path::Path::new(&v).exists() {
                out.push(vec![v]);
            } else {
                out.push(v.split_whitespace().map(str::to_string).collect());
            }
        }
    }
    out.push(vec!["python".into()]);
    out.push(vec!["python3".into()]);
    out.push(vec!["py".into(), "-3".into()]);
    out
}

/// The interpreter command line (program + leading args), probed once per process.
pub fn find_python() -> Option<Vec<String>> {
    static FOUND: OnceLock<Option<Vec<String>>> = OnceLock::new();
    FOUND.get_or_init(|| candidates().into_iter().find(|c| probe(c))).clone()
}

#[cfg(windows)]
fn no_window(c: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    c.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn no_window(_c: &mut Command) {}

// ----------------------------------------------------------------------------- cache
type CacheMap = HashMap<u64, Result<ScriptOutput, ScriptError>>;

fn cache() -> &'static Mutex<CacheMap> {
    static CACHE: OnceLock<Mutex<CacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_key(script: &str, params: &[(String, f64)]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    runtime::RUNTIME_VERSION.hash(&mut h);
    runtime::INVENTIA_FS_PY.hash(&mut h);
    runtime::BOOTSTRAP_PY.hash(&mut h);
    script.hash(&mut h);
    let mut p: Vec<(&str, u64)> = params.iter().map(|(k, v)| (k.as_str(), v.to_bits())).collect();
    p.sort();
    p.hash(&mut h);
    h.finish()
}

/// Drops all cached results (e.g. after the user edits the runtime or switches interpreters).
pub fn clear_cache() {
    if let Ok(mut c) = cache().lock() {
        c.clear();
    }
}

// ----------------------------------------------------------------------------- running
/// Runs `script` with `params` using the default timeout, returning a cached result if available.
pub fn run_script(script: &str, params: &[(String, f64)]) -> Result<ScriptOutput, ScriptError> {
    run_script_with_timeout(script, params, default_timeout())
}

pub fn run_script_with_timeout(script: &str, params: &[(String, f64)], timeout: Duration) -> Result<ScriptOutput, ScriptError> {
    if python_disabled() {
        return Err(ScriptError::PythonNotFound("Python custom features are disabled on this server".into()));
    }
    if !is_trusted(script) {
        return Err(ScriptError::Untrusted);
    }
    let key = cache_key(script, params);
    if let Some(hit) = cache().lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let res = run_uncached(script, params, timeout);
    let cacheable = !matches!(res, Err(ScriptError::Timeout(_) | ScriptError::PythonNotFound(_) | ScriptError::Spawn(_)));
    if cacheable && let Ok(mut c) = cache().lock() {
        if c.len() >= CACHE_CAPACITY {
            c.clear();
        }
        c.insert(key, res.clone());
    }
    res
}

fn run_uncached(script: &str, params: &[(String, f64)], timeout: Duration) -> Result<ScriptOutput, ScriptError> {
    let py = find_python().ok_or_else(|| ScriptError::PythonNotFound("tried INVENTIA_PYTHON, python, python3, py -3".into()))?;
    let params_map: serde_json::Map<String, serde_json::Value> = params.iter().map(|(k, v)| (k.clone(), serde_json::json!(v))).collect();
    let request = serde_json::json!({
        "params": params_map,
        "script": script,
        "modules": [["inventia_fs", runtime::INVENTIA_FS_PY]],
    });
    let payload = serde_json::to_vec(&request).map_err(|e| ScriptError::Protocol(e.to_string()))?;

    let mut cmd = Command::new(&py[0]);
    cmd.args(&py[1..]).arg("-I").arg("-c").arg(runtime::BOOTSTRAP_PY);
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONDONTWRITEBYTECODE", "1");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    no_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| ScriptError::Spawn(e.to_string()))?;

    let mut stdin = child.stdin.take().ok_or_else(|| ScriptError::Spawn("no stdin".into()))?;
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
    });
    let mut out_pipe = child.stdout.take().ok_or_else(|| ScriptError::Spawn("no stdout".into()))?;
    let mut err_pipe = child.stderr.take().ok_or_else(|| ScriptError::Spawn("no stderr".into()))?;
    let out_reader = std::thread::spawn(move || read_capped(&mut out_pipe));
    let err_reader = std::thread::spawn(move || read_capped(&mut err_pipe));

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_tree(&mut child);
                    let _ = writer.join();
                    return Err(ScriptError::Timeout(timeout));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                kill_tree(&mut child);
                return Err(ScriptError::Protocol(e.to_string()));
            }
        }
    };
    let _ = writer.join();
    let (out_bytes, out_truncated) = out_reader.join().unwrap_or_default();
    let (err_bytes, _) = err_reader.join().unwrap_or_default();
    if out_truncated {
        return Err(ScriptError::Protocol(format!("script output exceeds {} MB", MAX_OUTPUT_BYTES >> 20)));
    }
    let stdout = String::from_utf8_lossy(&out_bytes).into_owned();
    let stderr = String::from_utf8_lossy(&err_bytes).into_owned();

    let Some(idx) = stdout.rfind(RESULT_MARKER) else {
        let tail: String = stderr.chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(ScriptError::Protocol(format!("Python exited with {status} without a result. {}", tail.trim())));
    };
    let json_text = stdout[idx + RESULT_MARKER.len()..].trim();
    let env: serde_json::Value = serde_json::from_str(json_text).map_err(|e| ScriptError::Protocol(format!("bad result JSON: {e}")))?;
    let captured = env["stdout"].as_str().unwrap_or_default().to_string();

    if !env["ok"].as_bool().unwrap_or(false) {
        let err = &env["error"];
        let py_line = err["line"].as_u64().map(|l| l as u32);
        return Err(ScriptError::Python {
            kind: err["type"].as_str().unwrap_or("Error").to_string(),
            message: err["message"].as_str().unwrap_or_default().to_string(),
            py_line,
            traceback: err["traceback"].as_str().unwrap_or_default().to_string(),
        });
    }

    let result = &env["result"];
    let ops = result["ops"].as_array().cloned().unwrap_or_default();
    let messages: Vec<ScriptMessage> = serde_json::from_value(result["messages"].clone()).unwrap_or_default();
    if !ops.is_empty() {
        return Ok(ScriptOutput::OpList { ops, messages, stdout: captured });
    }
    let hint = messages.iter().map(|m| format!("; {}", m.text)).collect::<String>();
    Err(ScriptError::NoGeometry(hint))
}

/// Read a pipe to EOF keeping at most [`MAX_OUTPUT_BYTES`] (the rest is drained and dropped so
/// the child never blocks on a full pipe). Returns `(bytes, truncated)`.
fn read_capped(r: &mut impl Read) -> (Vec<u8>, bool) {
    let mut v = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if v.len() + n <= MAX_OUTPUT_BYTES {
                    v.extend_from_slice(&buf[..n]);
                } else {
                    truncated = true;
                }
            }
        }
    }
    (v, truncated)
}

/// Kill the child and every process it started (Windows: `taskkill /T`), then reap it.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let mut c = Command::new("taskkill");
        c.args(["/T", "/F", "/PID", &child.id().to_string()]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        no_window(&mut c);
        let _ = c.status();
    }
    let _ = child.kill();
    let _ = child.wait();
}
