# `inventia` Architecture Map

Multi-tab parametric CAD and assembly system in Rust 2024. It has a `winit` + `egui` + `wgpu` desktop client, a Bincode TCP RPC protocol, an OpenCASCADE `8.0.2` C++17 B-Rep kernel, a SQLite Merkle-DAG vault, and a server that runs as a local node or as a collaboration hub. Lasting design choices are recorded in [`DECISIONS.md`](./DECISIONS.md); verified cross-crate facts are in [`PROJECT.md`](./PROJECT.md).

## Layout and dependency direction

Shared libraries live in `crates/`; shipped binaries live in `apps/`. Apps depend on crates, never the reverse. Package and binary names keep the `inventia-` prefix; folder names drop it. Edges below come from the `Cargo.toml` files ([dev] = dev-dependency only):

```
inventia-math      (crates/math)      <- no inventia deps
inventia-fea       (crates/fea)       <- no inventia deps
inventia-protocol  (crates/protocol)  -> math
inventia-script    (crates/script)    <- no inventia deps
inventia-vault     (crates/vault)     -> math, protocol
inventia-render    (crates/render)    -> math, protocol (without `net`); builds for wasm32-unknown-unknown
inventia-kernel    (crates/kernel)    -> math, protocol, script
inventia-client-core (crates/client)  -> math, protocol (without `net`); builds for wasm32-unknown-unknown
inventia-server    (apps/server)      -> math, protocol, kernel, script, vault, fea; [dev] render (+ tungstenite for the web gateway)
inventia-studio    (crates/studio)    -> client-core, math, protocol, render
inventia-client    (apps/desktop)     -> studio, protocol
inventia-web       (apps/web)         -> client-core, protocol (without `net`); wasm32 only: studio, web-sys
inventia-assistant (crates/assistant) -> protocol, math, script (API reference); [dev] server (test node)
inventia-mcp       (apps/mcp)         -> assistant (tools only); [dev] server (test node)
```

`inventia-protocol` is the one crate of types both client and server use: wire messages, cloud/sync DTOs, `Permissions`, and the document format (`DocumentState`).

## Subsystem map

### Shared libraries (`crates/`)
1. **`inventia-math`**: [crates/math/README.md](../crates/math/README.md). `+Z`-up frames (`PlaneFrame3`), `#var` expressions (`eval_cad_expression`), Levenberg-Marquardt 2D sketch solver, planar loops, 6-DOF assembly solver (`solve_assembly`), WGSL POD structs (`gpu_types.rs`).
2. **`inventia-protocol`**: [crates/protocol/README.md](../crates/protocol/README.md). Length-prefixed Bincode framing (`write_frame` / `read_frame`), `ClientRequest` / `ServerResponse`, `CloudRequest` / `SyncRequest`, `DocumentSnapshot`, `SharedMesh` stubs, mate anchors, datum display, drawing / simulation / material models, `#var` rewrites.
3. **`inventia-kernel`**: [crates/kernel/README.md](../crates/kernel/README.md). OpenCASCADE FFI (`src/occt_ffi.rs`, `csrc/`), SDK staging in `build.rs`, feature-graph evaluation (`OcctKernel::rebuild_with_variables`), persistent face / edge ids, custom-script op-lists (`script_ops.rs`), STEP / DXF / drawing export.
4. **`inventia-vault`**: [crates/vault/README.md](../crates/vault/README.md). SQLite (WAL) blake3 Merkle DAG (`Commit -> Tree -> Tab -> Feature`), Argon2id accounts and sessions, teams, ACLs, 3-way item merge (`merge_states`), `IdAllocator`.
5. **`inventia-script`**: [crates/script/README.md](../crates/script/README.md). Embedded `inventia_fs` Python runtime and the external `python -I` runner (`runner::run_script`).
6. **`inventia-fea`**: [crates/fea/README.md](../crates/fea/README.md). Pure-Rust tetrahedral meshing, linear static FEA and SIMP topology optimisation (generative design phase 1).
7. **`inventia-render`**: [crates/render/README.md](../crates/render/README.md). Reversed-Z 4x MSAA viewport (`CadViewportRenderer`), retained `GpuScene`, overlays (`build_dynamic_overlay`), simulation result rendering, BVH picking (`PickScene`). Part 1: [pipeline and scene](../crates/render/docs/pipeline-and-scene/README.md). Part 2: [overlays and picking](../crates/render/docs/overlays-and-picking/README.md).
8. **`inventia-client-core`**: [crates/client/README.md](../crates/client/README.md). Platform-neutral client logic shared by the desktop and web apps, built for wasm32: RPC request queue / view-only gate / mesh rehydration behind a `Transport` trait (`rpc`), `MeshStore`, collaboration state (`CloudState`), selection keys, sketch reference projection, `#var` helpers.

### Server (`apps/server`, `inventia-server`): [apps/server/README.md](../apps/server/README.md)
9. **Engine**: [docs/engine](../apps/server/docs/engine/README.md). `ServerEngine` tabs (Part Studio, Assembly, Drawing, Simulation), undo / redo, assembly mates and drags, per-connection `MeshLedger`, simulation jobs.
10. **Node**: [docs/node](../apps/server/docs/node/README.md). CLI / TOML / env config, `start_node` TCP daemon, `DocSession` per open document, `SyncManager` hub replication, `xref::Resolver` for `inventia://` references.
11. **Hub**: [src/hub](../apps/server/src/hub/README.md). `--hub` server (`start_hub`) over a vault. It enforces auth, ACLs and compare-and-swap ref updates and relays live events. It never evaluates geometry.
11a. **Web gateway**: [docs/gateway](../apps/server/docs/gateway/README.md). `--hub --gateway` (off by default): WebSocket front-end for browser tabs; one account node per hub account, one client registration per tab.

### User interface (`crates/studio`, `inventia-studio`): [crates/studio/README.md](../crates/studio/README.md)
One interface for both programs: `apps/desktop` runs it in a window (`run_desktop`), `apps/web` on a canvas (`run_web`). What a browser does differently (files, clipboard, settings, GPU start) is in `platform.rs` and `gpu_host.rs`.
12. **Part 1: shell and viewport**: [docs](../crates/studio/docs/shell-and-viewport/README.md). `StudioApp`, the TCP / TLS transport of `RpcClientHandle` (connect or spawn the node), scene sync, viewport input, selection, assembly drag, view cube and navigation.
13. **Part 2: sketcher**: [docs](../crates/studio/docs/sketcher/README.md). `ActiveSketchSession`, reference projection.
14. **Part 3: studio panels**: [docs](../crates/studio/docs/studio-panels/README.md). `ClientUiState`, `draw_ui`, trees, inspectors, Drawing and Simulation tabs.
15. **Part 4: dialogs and variables**: [docs](../crates/studio/docs/dialogs-and-variables/README.md). Feature dialogs, Replicate, `#var` and configuration tables, launcher.
16. **Part 5: collaboration UI**: [src/collab](../crates/studio/src/collab/README.md). Home, accounts, teams, sharing, versions and merge, document picker, toasts.

### Web client (`apps/web`, `inventia-web`): [apps/web/README.md](../apps/web/README.md)
16a. **Browser app** (wasm32, D13): the interface of `crates/studio` (WebGPU, WebGL2 fallback) plus the connection: one wasm instance and one gateway WebSocket per browser tab (`link::WebLink`: sign-in, reconnect with the session token). Built to static files by `deploy/build_web.py`.

### AI chat (`crates/assistant`, `inventia-assistant`): [crates/assistant/README.md](../crates/assistant/README.md)
16a. **AI chat** (desktop): the user connects a model (OpenRouter sign-in, own key, or a local program); a worker thread runs the conversation and calls the same tools as the MCP server over its own node connection. Panel: `crates/studio/src/assistant_panel.rs`.

### MCP server (`apps/mcp`, `inventia-mcp`): [apps/mcp/README.md](../apps/mcp/README.md)
16b. **AI agent tools** (off by default): MCP over stdio (JSON-RPC 2.0, no listener) started by an MCP client; talks to the local node over loopback as its signed-in user. Tools to read (documents, snapshot, faces and edges, pictures), to edit (`--allow-edits`: sketches, features, variables, parts, assemblies, drawings, stress studies, versions and branches, undo, many edits in one batch; Python scripts with `--allow-scripts`) and `export` (`--export-dir`); every edit reports shortly what changed. No vault document management except creating a local document.

### Tooling
17. **`deploy/`**: [deploy/README.md](../deploy/README.md). Python scripts for OCCT setup (prebuilt SDK on Windows, source build on Linux), release ZIP, NSIS installer, the `version.json` update manifest and the web client's static build (`build_web.py`).
17a. **CI**: `.github/workflows/release.yml` (Windows x64 release packaging) and `.github/workflows/linux.yml` (wasm32 check of `apps/web`; Linux x64 on `manylinux_2_28`: OCCT source build, `cargo check` + `cargo test`). Build platforms: Windows x64 (MSVC) and Linux x64; see [`PROJECT.md`](./PROJECT.md) §8.
18. **`tools/check-docs.py`**: reports doc references (paths, crate names, identifiers in backticks) that do not exist in the repo. Run `python tools/check-docs.py` after editing docs.

## How subsystems connect
- **Client to local node**: `RpcClientHandle::connect_or_spawn` connects to `DEFAULT_SERVER_ADDR` (`127.0.0.1:7878`) or, for a local address, spawns the `inventia-server` binary and checks `WIRE_PROTOCOL_VERSION` with Ping / Pong. Every link runs on `inventia_protocol::transport::NetStream`: plaintext over loopback, TLS otherwise (self-signed node certificate pinned on first use by the client; the hub certificate verified by webpki roots or pinned by the node). Frames are capped at 1 GiB (`MAX_FRAME_BYTES`); unauthenticated peers (hub, web gateway and non-loopback node clients before sign-in) at 64 KiB (`PRE_AUTH_MAX_FRAME_BYTES`), and every decoded `ClientRequest` passes `validate()` (finite numbers) before the engine sees it. `Snapshot`s carry `MeshStubInfo` stubs for meshes the connection's `MeshLedger` has already sent. The client's `MeshStore` (`DEFAULT_BUDGET_BYTES`, 512 MiB LRU) rehydrates them or asks with `RequestMeshes`.
- **Client frame**: window events go through `egui` to the sketch session, `ClientUiState` and assembly drag sync. On redraw, the viewport scene syncs `inventia-render`'s retained scene with at most `MESH_UPLOAD_BUDGET_BYTES` (48 MiB) of uploads per frame. `build_dynamic_overlay` adds previews, sketches and gizmos, and `draw_ui` draws the panels and dialogs.
- **Node, kernel, scripts and vault**: each open document on the node is a `DocSession` that wraps a `ServerEngine`. Edits rebuild tabs through `OcctKernel` (`inventia-kernel`). Custom-script features call `inventia_script::runner` from `script_ops.rs`. Cross-document `inventia://` imports resolve through `xref::Resolver` (`MAX_REFERENCE_DEPTH = 16`). Results are committed as canonical `DocumentState` trees into the node's `Vault`.
- **Simulation**: Simulation tabs convert protocol study DTOs into `inventia-fea` inputs in `apps/server/src/simulation.rs`. They mesh, solve and (engine API only: `ServerEngine::optimize_simulation_topology`) topology-optimise on a named worker thread and stream progress and results back.
- **Browser to gateway** (D13, `apps/web`): a tab opens `wss://<hub host>:7880/` (`DEFAULT_GATEWAY_PORT`), passes the `Origin` allow-list, and sends one bincode `ClientRequest` per binary WebSocket message (`encode_message` / `decode_message`; 64 KiB until signed in). `GatewayAuth` (password or token) is verified by the hub; the gateway then runs the tab as a client of that account's node (`Node::open` without a listener, signed in to the hub with the account's session), so permissions, commit authors and sync are the account's. Web tabs cannot use server file paths, Python scripts, other servers or local documents.
- **LAN client to node**: a node binds `127.0.0.1` unless started with `--allow-remote --remote-hub <hub>`. A non-loopback client then connects over TLS and signs in with `GatewayAuth`; the node verifies it with that hub and serves it exactly like a gateway tab (shared `remote_clients::AccountHost`: account node per hub account, per-address sign-in backoff, same restrictions). Loopback clients stay the node's own user.
- **AI chat to provider**: HTTPS from the desktop (`ureq`, no redirects) with the user's key, streamed; the node and hub take no part in it.
- **MCP client to node**: an MCP client starts `inventia-mcp`, which speaks MCP on stdin / stdout and the desktop's `ClientRequest` / `ServerResponse` frames to a loopback node (`--node`, non-loopback refused). Each tool call is one or a few requests, each with a `Ping` barrier. The node applies its usual checks (`validate()`, permissions, read-only); the MCP server additionally refuses edits on view-only targets, new Python code without `--allow-scripts` and STEP-import features, and sends no cloud request but `ListDocuments`, `OpenDocument` and a local `CreateDocument`.
- **Node to hub**: when signed in to a hub (`DEFAULT_HUB_PORT` 7979, `Hello(CLOUD_PROTOCOL_VERSION)`), `SyncManager` exchanges blake3 objects and compare-and-swap ref updates (`SyncRequest` / `SyncResponse`). It merges locally with `inventia_vault::merge_states`.
- **Versions**: `WIRE_PROTOCOL_VERSION`, `CLOUD_PROTOCOL_VERSION` and the vault `SCHEMA_VERSION` are bumped whenever a format changes. Mismatched peers and databases are refused, never migrated (see `AGENTS.md` §0).
