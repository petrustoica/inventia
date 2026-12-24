# PROJECT.md — `inventia` Technical Specification (Verified Against Code)

> **Purpose**: the facts that cross crate boundaries, each checked against the code. Per-crate detail lives in each crate's README (linked below). The subsystem map and data flow are in [`docs/architecture.md`](./architecture.md), and design choices in [`docs/DECISIONS.md`](./DECISIONS.md). When a value here changes in code, update it here in the same session (`AGENTS.md` §0 rule 4).

---

## §1. Workspace

| Package (folder) | Role | README |
| :--- | :--- | :--- |
| `inventia-math` (`crates/math`) | Frames, expressions, sketch and assembly solvers, WGSL POD structs | [`crates/math/README.md`](../crates/math/README.md) |
| `inventia-protocol` (`crates/protocol`) | Wire framing and messages, cloud/sync DTOs, `Permissions`, `DocumentState`, `SharedMesh` | [`crates/protocol/README.md`](../crates/protocol/README.md) |
| `inventia-kernel` (`crates/kernel`) | OpenCASCADE `8.0.2` FFI, feature evaluation, persistent ids, STEP / DXF / drawing export | [`crates/kernel/README.md`](../crates/kernel/README.md) |
| `inventia-vault` (`crates/vault`) | SQLite Merkle DAG, accounts, teams, ACLs, 3-way merge | [`crates/vault/README.md`](../crates/vault/README.md) |
| `inventia-script` (`crates/script`) | `inventia_fs` Python runtime and `python -I` runner | [`crates/script/README.md`](../crates/script/README.md) |
| `inventia-fea` (`crates/fea`) | Tetrahedral meshing, linear static FEA and SIMP topology optimisation | [`crates/fea/README.md`](../crates/fea/README.md) |
| `inventia-render` (`crates/render`) | `wgpu` reversed-Z viewport, retained scene, overlays, picking; builds for `wasm32-unknown-unknown` | [`crates/render/README.md`](../crates/render/README.md) |
| `inventia-client-core` (`crates/client`) | Platform-neutral client logic (RPC queue behind a `Transport` trait, `MeshStore`, `CloudState`, selection, sketch refs, `#var` helpers); builds for `wasm32-unknown-unknown` | [`crates/client/README.md`](../crates/client/README.md) |
| `inventia-server` (`apps/server`) | Engine, local node daemon, `--hub` server | [`apps/server/README.md`](../apps/server/README.md) |
| `inventia-studio` (`crates/studio`) | The user interface, shared by desktop and web | [`crates/studio/README.md`](../crates/studio/README.md) |
| `inventia-client` (`apps/desktop`) | Desktop program (starts the interface in a window) | [`crates/studio/README.md`](../crates/studio/README.md) |
| `inventia-assistant` (`crates/assistant`) | CAD tools for AI agents and the desktop's "AI chat" with a model the user connects | [`crates/assistant/README.md`](../crates/assistant/README.md) |
| `inventia-mcp` (`apps/mcp`) | MCP server over stdio for AI agents: model, inspect, picture, assemble and export through the local node; off by default | [`apps/mcp/README.md`](../apps/mcp/README.md) |
| `inventia-web` (`apps/web`) | Browser program (wasm32, WebGPU / WebGL2): the same interface over the hub's web gateway; one instance per tab; `deploy/build_web.py` | [`apps/web/README.md`](../apps/web/README.md) |

---

## §2. Safety

- `#![forbid(unsafe_code)]` is at the crate root of every crate except the kernel: `crates/{math,protocol,vault,script,fea,render,client,studio,assistant}/src/lib.rs`, `apps/server/src/{lib,main}.rs`, `apps/desktop/src/main.rs` and `apps/mcp/src/{lib,main}.rs`.
- `crates/kernel/src/lib.rs` has `#![deny(unsafe_code)]`. Only `crates/kernel/src/occt_ffi.rs` has `#![allow(unsafe_code)]`.
- Dependencies: `cargo audit` and `cargo deny check` (policy in `deny.toml`: crates.io only, no wildcard versions, permissive licences only, advisories fail) must pass. Workspace crates are `publish = false`.

## §3. Coordinates and units

- Right-handed, `+Z` up (`WORLD_UP_F64` in `crates/math/src/lib.rs`). Lengths are in mm.
- Angles: solver internals and kernel shape transforms use radians. Fields named `*_deg`, `DimensionKind::Angle`, and `eval_cad_expression` with `default_is_angle = true` use degrees. Check the signature before passing an angle.
- `inventia_fs` script API: mm and radians (see the script README). FEA inputs: see the units section of the fea README.

## §4. Versions and compatibility

| Constant | Value | Where |
| :--- | :--- | :--- |
| `APP_VERSION` | `0.0.1` (`[workspace.package] version`; shown as `APP_VERSION_LABEL`, "v0.0.1 alpha") | `crates/protocol/src/lib.rs` |
| `WIRE_PROTOCOL_VERSION` | `21` | `crates/protocol/src/messages.rs` |
| `CLOUD_PROTOCOL_VERSION` | `17` | `crates/protocol/src/cloud.rs` |
| `SCHEMA_VERSION` (vault) | `16` | `crates/vault/src/schema.rs` |
| `MAX_FRAME_BYTES` | 1 GiB | `crates/protocol/src/messages.rs` |
| `PRE_AUTH_MAX_FRAME_BYTES` | 64 KiB (before sign-in: hub peers, web gateway tabs, non-loopback node clients) | `crates/protocol/src/messages.rs` |

Bump a version whenever its format changes. Old peers and databases are refused, never migrated (`AGENTS.md` §0).

## §5. Network defaults

- Node: `DEFAULT_SERVER_ADDR` = `127.0.0.1:7878` (`crates/protocol/src/messages.rs`); the node binds **`127.0.0.1` by default** (`ServerConfig::default`). The desktop client connects to it, or spawns the `inventia-server` binary when the address is local (`RpcClientHandle::connect_or_spawn`). A node reachable from other machines needs `--allow-remote --remote-hub <hub>` (`[node] allow_remote` / `remote_hub`; binds `0.0.0.0` unless `--bind` is set), otherwise it refuses to start (exit 2); a failed bind is an error (no fallback). Non-loopback node clients use TLS and must sign in with an account of that hub (`GatewayAuth`) before anything but `Ping`; they then run as that account on its own account node (`<node data>/remote-accounts/<user id>/`), never as the node's user, and cannot use server files, Python scripts or local documents. `--allow-remote` disables Python custom features and STEP imports by file path in that node process.
- Hub: `DEFAULT_HUB_PORT` = `7979` (`crates/protocol/src/cloud.rs`), binds `0.0.0.0` by default. A connection whose unread replies exceed `MAX_REPLY_BACKLOG` (64 MiB) is not read until it drains (`hub/mod.rs`).
- Start-up: `inventia-server` prints its mode and every address it listens on (node, hub, gateway; for `0.0.0.0` also this machine's LAN address) to stdout (`config::startup_lines`). The desktop shows a refused hub address as "Nothing is listening at <address>" with how to start a hub (`collab::util::unreachable_message`).
- Sign-in throttling: the hub backs off failed sign-ins per account and per non-loopback peer address (`hub/throttle.rs`); the web gateway and an `--allow-remote` node apply the same per-address backoff with the real client address (`remote_clients.rs`), since the hub sees only their address.
- Web gateway: `DEFAULT_GATEWAY_PORT` = `7880` (`crates/protocol/src/gateway.rs`), **off by default**; hub mode only (`--hub --gateway`, `[gateway]`). Browser tabs connect with `wss://` (plain `ws://` only from loopback), must come from an `[gateway] allowed_origins` origin (empty = no browser) and sign in with a hub account (`GatewayAuth`) before anything but `Ping`; at most `max_clients` = 64 WebSockets. Connections still signing in (gateway and `--allow-remote` node) are capped at 64 in total and 8 per non-loopback address and closed 60 s after the accept (`remote_clients::{PRE_AUTH_MAX_CONNECTIONS, PRE_AUTH_MAX_PER_IP, PRE_AUTH_DEADLINE}`). Starting it disables Python custom features and STEP imports by file path in that process.
- TLS (D12, `crates/protocol/src/transport/`): loopback links may be plaintext; every non-loopback link (client -> node, node -> hub) must be TLS (rustls, `ring`), plaintext is refused. Servers use `[tls] cert_file` / `key_file` (e.g. Let's Encrypt) or a self-signed `tls-cert.pem` / `tls-key.pem` generated once in the data directory. Clients pin self-signed certificates on first use: desktop in `known_nodes.json` (client data dir), node in `<node data>/known_hubs.json`; node -> hub first tries the webpki roots. A changed pin is refused.
- AI chat (desktop): works only with a loopback node, in the open document, with that document's permissions. The user approves each new Python script. API keys: system credential store, sent only over HTTPS to their provider (or to this computer / local network).
- MCP server (`inventia-mcp`): stdio only, **no listener**; started by an MCP client, never by the node or desktop. Connects only to a loopback node (`--node`, default `DEFAULT_SERVER_ADDR`; non-loopback exits 2) as its signed-in user. Edits need `--allow-edits`, new Python code also `--allow-scripts`, STEP exports `--export-dir <dir>` (plain file names inside it); STEP-import features and every cloud request but `ListDocuments` / `OpenDocument` / local `CreateDocument` are refused.
- Cross-document references nest at most `MAX_REFERENCE_DEPTH` = 16 levels (`apps/server/src/xref.rs`).

## §6. GPU host-shared structs

All are `#[repr(C)]` + `Pod` + `Zeroable`, with sizes asserted at compile time or in tests. No bare `[f32; 3]` fields: pack 3-vectors with a companion scalar into `[f32; 4]`.

| Struct | Size | Defined in |
| :--- | :--- | :--- |
| `GpuCameraUniform` | 128 B (`view_proj`, `eye_hover`, `selection_params`, `section_plane`, `viewport`) | `crates/math/src/gpu_types.rs` |
| `GpuPointSprite` | 48 B | `crates/math/src/gpu_types.rs` |
| `GpuMeshVertex`, `GpuLineVertex` | multiples of 16 B (asserted) | `crates/math/src/gpu_types.rs` |
| `GpuSceneVertex` / `GpuEdgeVertex` | 32 B / 16 B | `crates/render/src/scene_cache.rs` |
| `GpuInstanceRecord` | 96 B | `crates/render/src/scene_cache.rs` |
| `GpuSelectionUniform` | 2064 B (`16 + MAX_SELECTION_KEYS * 8`) | `crates/render/src/scene_cache.rs` |
| `GpuHighlightUniform` | 32 B | `crates/render/src/scene_cache.rs` |

## §7. Memory budgets

- Client mesh cache: `DEFAULT_BUDGET_BYTES` = 512 MiB LRU (`crates/client/src/mesh_store.rs`).
- Client per-frame mesh upload: `MESH_UPLOAD_BUDGET_BYTES` = 48 MiB (`crates/studio/src/app.rs`).
- Render arenas: up to `ARENA_TARGET_BYTES` = 128 MiB each (`crates/render/src/scene_gpu.rs`).

## §8. Build platforms

- **Windows x64 (MSVC)**: prebuilt OpenCASCADE `8.0.2` SDK from `python deploy/setup_occt.py` in `vendor/occt/opencascade-8.0.2-vc14-64` (`inc/`, `win64/vc14/{lib,bin}`); `crates/kernel/build.rs` stages the `.lib` files and DLLs into `$OUT_DIR/occt_bin`. Built, tested and packaged (`.github/workflows/release.yml`).
- **Linux x64**: no prebuilt SDK exists, so `deploy/setup_occt.py` builds OCCT from the source tarball (SHA-256 pinned in `deploy/_common.py`, fail closed) into `vendor/occt/opencascade-8.0.2-linux-x64` (`include/opencascade/`, `lib/`). `build.rs` links the `libTK*.so` toolkits and stages them into `$OUT_DIR/occt_bin`, `target/<profile>` and `target/<profile>/deps`; `apps/server/build.rs` gives the server binaries a `$ORIGIN` rpath. Checked and tested by `.github/workflows/linux.yml` on `manylinux_2_28` (glibc 2.28) so the libraries run on current Debian/Ubuntu, Fedora and Arch. `.github/workflows/release.yml` packages Linux as an AppImage + tar.gz (`deploy/package_linux.py`), listed in `version.json`.
- Other targets (macOS, WebAssembly) are not supported by `inventia-kernel`; its `build.rs` panics on them.
- Per-user directories: Windows `%APPDATA%`; Linux XDG (`$XDG_CONFIG_HOME` / `$XDG_CACHE_HOME` / `$XDG_DATA_HOME`, else `~/.config`, `~/.cache`, `~/.local/share`) in `inventia-client` (`launcher::user_dir`) and `inventia-server` (`config::platform_config_dir`, `util::default_node_data_dir`).
