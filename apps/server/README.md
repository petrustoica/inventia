# `inventia-server`

Headless parametric CAD engine, local node daemon, self-hosted collaboration hub and web gateway, shipped as one binary (`src/main.rs`) plus a library (`src/lib.rs`). Every module is `#![forbid(unsafe_code)]`.

## Parts
- **[Part 1: Engine](./docs/engine/README.md)**: `lib.rs` (`ServerEngine`, `StudioTab`, `CollabHub`), `assembly.rs`, `datum_display.rs`, `drawing.rs`, `inspect.rs`, `simulation.rs`, `mesh_ledger.rs`, `bench.rs`, `scale_fixture.rs`, `examples/scale_bench.rs`.
- **[Part 2: Node](./docs/node/README.md)**: `main.rs`, `config.rs`, `node.rs`, `remote_clients.rs` (hub sign-in of remote clients, shared with the gateway), `session.rs`, `sync.rs`, `xref.rs`, `util.rs`.
- **[Part 3: Hub](./src/hub/README.md)**: `hub/mod.rs`, `hub/handlers.rs`, `hub/avatar.rs`, `hub/throttle.rs`, `hub/notices.rs`, `hub/admin.rs` (`inventia-server admin` tools and shell).
- **[Part 4: Web gateway](./docs/gateway/README.md)**: `gateway.rs` (WebSocket front-end for browser tabs, one account node per hub account).

## How the Parts Connect
- `main.rs` runs `inventia-server admin ...` (hub administration on the hub machine: `config::split_admin_args` + `hub::admin::run_cli` on the hub data folder, no listener; D14) before anything else. Otherwise it resolves `config::Settings` (`config::resolve`) and runs either `start_node` (`Mode::Node`, default `127.0.0.1:7878`, vault `node.sqlite3`; other machines only with `--allow-remote --remote-hub <hub>`, each signing in with a hub account) or `hub::start_hub_with_tls` (`Mode::Hub`, port `DEFAULT_HUB_PORT` = 7979, vault `hub.sqlite3`). Both listeners use `inventia_protocol::transport::accept`: loopback peers may be plaintext, non-loopback peers must use TLS (configured `[tls]` PEM files or a self-signed `tls-cert.pem` / `tls-key.pem` in the data directory). Both modes also start `config::spawn_maintenance` (vault GC + `VACUUM INTO` backups).
- **Node -> Engine**: each open `(document, branch | commit)` is one `DocSession` (`session.rs`) owning one `ServerEngine` with `vault_backed = true`; the node commits every mutation to the vault right after the engine applied it. `MeshLedger` runs in each connection's writer thread (`node::run_conn_writer`).
- **Node -> Hub**: `SyncManager` (`sync.rs`) keeps one worker + `HubConn` per remote and speaks `ClientRequest::Sync` / `ServerResponse::Sync` (plaintext to a loopback hub, else TLS: webpki roots or a first-use pin in `<node data>/known_hubs.json`). The node and the engine refuse `ClientRequest::Sync`; the hub refuses everything else. The hub uses only `inventia_vault::Vault` (no `ServerEngine`, no kernel).
- **Gateway / LAN client -> account node -> Hub**: `gateway::start_gateway` (hub mode, `--gateway`, off by default; WebSockets on port 7880, `wss://` unless loopback, `Origin` allow-list) and the node's non-loopback clients (`--allow-remote`) both go through `remote_clients::AccountHost`: the hub verifies the account, sign-in failures back off per client IP, and the client runs on that account's node (`Node::open` without a listener, `node::serve_client` with the remote restrictions). Starting one disables Python scripts and path-based STEP imports process-wide.
- **Desktop**: `apps/desktop` does not link this crate; it spawns the `inventia-server` binary with `--bind <addr>` and talks to it over TCP, or TLS with a pinned certificate for a non-loopback node (`crates/studio/src/tcp_link.rs`).

## Dependencies
- Runtime: `inventia-math`, `inventia-protocol`, `inventia-kernel` (OCCT; `StudioTab::kernel` is a concrete `Box<OcctKernel>`), `inventia-vault`, `inventia-fea` (simulation), `glam`, `log`, `env_logger`, `serde`, `serde_json`, `bincode`, `toml`, `rusqlite` (`bundled`, used by `config::backup_sqlite`), `image`, `tungstenite` 0.30 (`handshake` only; sync WebSocket framing for the gateway).
- `inventia-script`: `gateway.rs` (`runner::disable_python`) and `tests/script_part_metadata.rs`.
- Dev: `inventia-render` (used by `tests/assembly_sketch_import.rs` and `src/assembly_tests.rs`).
- Dependents: `inventia-mcp` (`apps/mcp`) as a dev-dependency only (in-process test node via `start_node`); no runtime dependents.
- Build script: `build.rs` gives every target a `-Wl,-rpath,$ORIGIN` on Linux so the binaries load the OCCT `libTK*.so*` files staged beside them (`crates/kernel/build.rs`); nothing on Windows.

## Tests
```powershell
cargo test -p inventia-server                  # lib unit tests + main.rs tests + tests/*.rs
cargo test -p inventia-server --test simulation_run
cargo test --release -p inventia-server -- --ignored --nocapture scale_
```
- Unit test modules: `src/assembly_tests.rs`, `src/client_request_tests.rs`, `src/node_tests.rs`, `src/review_tests.rs`, `src/scale_tests.rs`, `src/wire_tests.rs`, `src/hub/tests.rs` (with `src/hub/admin_tests.rs`), plus inline `mod tests` in `lib.rs`, `config.rs`, `datum_display.rs`, `gateway.rs`, `remote_clients.rs`, `util.rs`, `main.rs`.
- Integration tests (`tests/`, public `ServerEngine` API only): `assembly_bounds.rs`, `assembly_connector_visibility.rs`, `assembly_sketch_import.rs`, `drawing_tab.rs`, `drawing_views.rs`, `mate_reference_offsets.rs`, `mate_repair.rs`, `replicate_edges.rs`, `script_part_metadata.rs` (skips without Python 3), `tls_links.rs` (node / hub TLS over loopback, pin mismatch, configured PEM files, `[tls]` config), `web_gateway.rs` (WebSocket tabs, sign-in, origins, `wss://`, per-address throttle), `node_remote_access.rs` (loopback default, no bind fallback, LAN client hub sign-in), `simulation_run.rs`, `simulation_stages.rs`, `simulation_study.rs`, `simulation_topology.rs` (topology optimisation through the engine API).
- `tests/simulation_run.rs` `part_studio_cantilever_runs_off_thread_and_goes_stale` was flaky until the `inventia-fea` mesher deterministic (`crates/fea/tests/determinism.rs`); a failure now is a real regression.
- `#[ignore]`d (heavy): `scale_benchmark`, `scale_soak_two_clients`, `scale_step_kernel_breakdown` in `src/scale_tests.rs`.
