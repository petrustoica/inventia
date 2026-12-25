# Log files (`inventia-log`)

One way of logging for every program (`#![forbid(unsafe_code)]`, native only). `start(Setup)` at the top of `main`; keep the `Running` it answers until the end.

- **Where**: `user_logs_dir()`: `%APPDATA%\inventia\logs`, `~/.local/share/inventia/logs`; `INVENTIA_LOG_DIR` overrides it (`off` = no files). A server with a chosen data folder logs to `<data folder>/logs`. Files: `client.log`, `server.log`, `hub.log`, `mcp.log`.
- **`RotatingFile`**: at 10 MB (`MAX_FILE_BYTES`) `x.log` becomes `x.1.log`; `OLD_FILES` (4) are kept. Several processes may write to one file, so every line carries the process id.
- **Crashes**: a panic is logged with its place and call stack. Each run holds a locked `<name>-<pid>.running` file; one that nobody holds is reported by the next start ("did not end by itself"). Crashes inside native code: `inventia_kernel::work::write_crash_dumps` writes `server-crashes.log` (what was computed, code, module + offset; on Windows also a `.dmp` with stacks).
- **`Watch`**: reports a thread that is busy with one thing for too long, while it lasts.
- **`recent(dir, bytes)`**: the end of each log, for "Copy diagnostics" in the settings.

**What goes in**: requests by name with time and size, slow steps (over 1 s) with the feature's name, frame times per minute, errors. **Never**: passwords, keys, sign-in tokens, document contents.

`RUST_LOG` (client, MCP) and `--log-level` (server) set the detail, e.g. `info,inventia_server=debug`.

## Tests
`cargo test -p inventia-log`: `tests/files.rs`. Native crash reports: `crates/kernel/tests/crash_report_tests.rs`.
