# `inventia-script`

Runs the native Python scripts of custom features in an external Python 3 process (`python -I`). Scripts import the embedded `inventia_py` runtime, whose calls only append operations to an op-list; `inventia-kernel` (`script_ops::evaluate_ops_with_meta`) then evaluates that list with exact OpenCASCADE operations. Scripts are written in Python directly.

## Rust API
- **`runtime`** (`runtime.rs`): `INVENTIA_PY` / `BOOTSTRAP_PY` (the embedded `.py` sources via `include_str!`), `SCRIPT_API_MD` (`python/API.md`: the reference for people and AI agents; `crates/kernel/tests/custom_script_tests.rs` builds its examples and checks that it names every function, so update it with the module), `RUNTIME_VERSION = 4` (result-cache key only; distinct from the op-list `"version": 2`), `is_v2_script(script)` (true when any line, after leading whitespace, starts with `import inventia_py` or `from inventia_py`).
- **`runner`** (`runner.rs`): `run_script(script, params)` (default timeout), `run_script_with_timeout(script, params, timeout)`, `find_python()`, `default_timeout()`, `set_default_timeout(Duration)`, `clear_cache()`, `MAX_OUTPUT_BYTES = 64 << 20`, `disable_python()` / `python_disabled()` (process-wide, permanent: every run returns `PythonNotFound("... disabled on this server")` without spawning; `inventia-server` calls it for the web gateway and `--allow-remote` nodes). `params` is `&[(String, f64)]`.
- **`ScriptOutput::OpList { ops, messages, stdout }`**: `ops` is raw `serde_json::Value`; `messages` are `ScriptMessage { level, text }` (`"info"` / `"warning"`); `stdout` is what the script printed.
- **Trust** (`runner.rs`): only sources passed to `trust_script(script)` (returns the blake3 `script_hash`) or restored with `trust_hashes` run; `is_trusted`. Everything else is `ScriptError::Untrusted`, checked before the result cache. Per process and closed by default: the node stores the list, tests trust their own scripts.
- **`ScriptError`**: `PythonNotFound`, `Untrusted`, `Timeout(Duration)`, `Spawn`, `Python { kind, message, py_line, traceback }`, `Protocol` (no/bad result envelope, output over the cap), `NoGeometry` (empty `ops`; message texts appended as a hint). `Display` renders `FeatureError` as `Feature error (script line N): ...`.

## Execution pipeline (`runner.rs`, `bootstrap.py`)
1. `find_python()` probes `INVENTIA_PYTHON` (an existing path, else split on whitespace, e.g. `py -3`), then `python`, `python3`, `py -3`; a candidate passes if `-c "import sys; print(sys.version_info[0])"` prints `3` within 8 s. The result is cached for the process in a `OnceLock`.
2. Stdin gets one JSON document `{"params", "script", "modules": [["inventia_py", <source>]]}`; the command is `<python> -I -c <BOOTSTRAP_PY>` with `PYTHONIOENCODING=utf-8`, `PYTHONDONTWRITEBYTECODE=1`, no shell, and `CREATE_NO_WINDOW` on Windows.
3. `bootstrap.py` registers each module in `sys.modules`, calls `inventia_py._begin(params)`, then `exec`s the script as `<custom_script>` with `__name__ == "__main__"`, a `params` dict, and every identifier-shaped param name injected as a global. Script stdout is captured (last 20,000 chars kept); exceptions become `{type, message, line, traceback}` (traceback trimmed to its last 4,000 chars, `line` = last `<custom_script>` frame).
4. The bootstrap writes `@@INVENTIA_RESULT@@` + `{"ok", "result", "stdout", "error"}` to the real stdout; the runner parses the JSON after the last marker (`rfind`).
5. Timeout: `default_timeout()` = `set_default_timeout` value, else `INVENTIA_SCRIPT_TIMEOUT_MS` (> 0), else 10 s. On expiry the tree is killed (Windows `taskkill /T /F /PID`, then `Child::kill`).
6. stdout and stderr are drained on separate threads, each capped at `MAX_OUTPUT_BYTES`; stdout over the cap is `ScriptError::Protocol("script output exceeds 64 MB")`. Without a marker, the last 2,000 chars of stderr go into the `Protocol` error.
7. Cache: up to `CACHE_CAPACITY = 128` entries keyed by a `DefaultHasher` over `RUNTIME_VERSION`, both runtime sources, the script and the sorted `(name, f64 bits)` params. All results are cached except `Timeout`, `PythonNotFound`, `Spawn`; at capacity the whole map is cleared.

## Python runtime API (`inventia_py.py`)
Units: **mm and radians** everywhere (`Sketch.arc`, `revolve`, `mat_rotate`, `rotate`, `pattern_circular`, `regular_polygon`, `ellipse`). The script world is the feature's local frame: XY = the feature's sketch plane, `+Z` its normal.
- **Planes**: `Plane(origin, normal, x)` (`to_world`, `from_world`, `offset`), `PLANE_XY`, `PLANE_XZ` (normal `-Y`), `PLANE_YZ`.
- **Sketch** (2D, chainable): `line`, `arc3`, `arc(center, r, start, end)` (CCW), `circle`, `polyline`, `polygon`, `rect`, `center_rect`, `regular_polygon`, `slot`, `ellipse`, `spline` (Catmull-Rom), `bezier`; `loops()`, `regions(filter_inner)`, `profile(filter_inner=True)` -> `Profile` (combine with `+`, same plane only).
- **Solids** (return `Body` handles): `extrude(profile, depth, mode, targets, symmetric, depth2, through_all, direction, id)`, `revolve(profile, axis_origin, axis_direction, angle=2*pi, ...)`; `mode` is `new` / `add` / `remove` / `intersect` (non-`new` needs existing `targets`, `None` = all live bodies).
- **Booleans**: `boolean(kind, targets, tools, keep_tools)`, `union(*bodies)`, `subtract`, `intersect`.
- **Transforms**: `transform`, `translate`, `rotate` (move unless `copy=True`), `mirror(bodies, plane, copy=True, merge=False)`, `pattern(bodies, matrices, merge)`, `pattern_linear`, `pattern_circular`; matrices are 3x4 row-major from `mat_identity`, `mat_translate`, `mat_rotate`, `mat_mirror`, `mat_mul` (a after b), `mat_apply`.
- **Edges**: `fillet(bodies, radius, edges)`, `chamfer(bodies, distance, edges, distance2)` with selectors `edges_all`, `edges_parallel`, `edges_in_plane`, `edges_near(points, tolerance=0.5)`, `edges_straight`, `edges_curved`, `edges_and`, `edges_or` (resolved by the kernel on the real B-Rep). `delete(bodies)`, `bodies()` (live bodies).
- **Part metadata**: `set_name`, `set_appearance(bodies, color, transparent=None)` (RGB/RGBA in `0..1`; `transparent` defaults to alpha < 1), `set_material(bodies, name, density, youngs_modulus_mpa, poisson_ratio, yield_strength_mpa, ultimate_strength_mpa=None)` (full material: g/cm3 and MPa, 0 <= nu < 0.5, ultimate defaults to the yield; there is no density-only form); also chainable `Body.set_name/set_appearance/set_material`.
- **Params & messages**: `PARAMS`, `param(name, default=0.0)`, `info`, `warn` (level `"warning"`), `error(msg)` (raises `FeatureError`), `FeatureError`.

## Op-list format
`_result()` returns `{"version": 2, "ops", "messages", "bodies"}` (`bodies` = live ids). Each op has an `"op"` key: `extrude`, `revolve`, `boolean`, `transform`, `pattern` (also used for `copy=True` transforms and non-merged mirrors), `mirror` (only with `merge=True`), `fillet`, `chamfer`, `delete`, `meta` (one per body, carrying `name`, `color`+`transparent`, or `density`). Profiles are `{"plane": {origin, normal, x}, "regions": [{"outer", "holes"}]}` with segments `{"t": "l"|"a"|"c"}`. Body ids are `extrude1`, `revolve2`, ...; copies are `<prefix>.<source id>`.

## Invariants & rules
- `#![forbid(unsafe_code)]` (`lib.rs`).
- **Not sandboxed.** `-I` only isolates `sys.path` / env vars / user site; the script runs with the user's full privileges (files, network, subprocesses). Scripts are code, which is why only trusted ones run. A server that rebuilds other people's documents (the web gateway) must call `disable_python()`.
- Only rigid transforms: `_check_rigid` rejects any 3x4 matrix whose 3x3 part is not orthonormal (no scaling).
- Bump `RUNTIME_VERSION` whenever `inventia_py.py` or `bootstrap.py` changes semantics (the sources are hashed too, but the version is the explicit contract).

## Gotchas
- `find_python()` is resolved once per process; changing `INVENTIA_PYTHON` later has no effect, and `clear_cache()` only clears results.
- The cache key ignores `timeout`, so a cached deterministic error or result is returned regardless of timeout; `Timeout` itself is never cached.
- The kernel (`script_ops::build_bodies`) refuses scripts for which `is_v2_script` is false; the `"version"` field is not checked by the kernel.
- The kernel `meta` op also accepts a `"material"` key (library name or `PartMaterial` object) that the Python API does not emit; a bare `density` renames the material to `"Custom"`.
- Part name / colour metadata from a script is applied only to parts the feature creates: mode `New`, or `Add` when there are no bodies yet (`crates/kernel/src/lib.rs`, custom-script branch). Bodies merged into or cut from existing parts leave those parts' name and colour unchanged.
- Sketch curves are chained into loops by endpoint tolerance; open chains are dropped with a `warn`. `spline`, `bezier` and `ellipse` become polylines.
- A script printing to `sys.__stdout__` bypasses capture and counts against the output cap.

## Tests
```powershell
cargo test -p inventia-script
```
`tests/runner_tests.rs`: a native `inventia_py` script returns `ScriptOutput::OpList` with params in the ops; timeout, non-op-list output -> `NoGeometry`, 80 MiB stdout flood -> `Protocol` "exceeds", and `ZeroDivisionError` -> `ScriptError::Python`. Tests return early (skip) when no Python 3 is found. `tests/python_disabled_tests.rs` (own binary: the switch is global) checks `disable_python`. Kernel-side op evaluation is tested in `crates/kernel/tests/custom_script_tests.rs` and `script_part_metadata_tests.rs`. `untrusted_and_changed_scripts_do_not_run` proves that an unknown or edited script is not executed.

## Dependencies and dependents
- Depends on `blake3` (script hashes), `serde`, `serde_json`; `inventia-protocol` is declared in `Cargo.toml` but not used by the sources.
- Used by `inventia-kernel` (`crates/kernel/src/script_ops.rs` and its tests).
