# AGENTS.md — `inventia` Operational Contract

`inventia` is a collaborative parametric CAD & assembly engine built in **Rust 2024 + `wgpu` (WGSL) + `egui`** and backed by prebuilt **OpenCASCADE Technology (`OCCT 8.0.2`)** and a content-addressed **SQLite Merkle-DAG vault** (`inventia-vault`).

Read this file completely. Read [`docs/architecture.md`](./docs/architecture.md), [`docs/PROJECT.md`](./docs/PROJECT.md), [`docs/DECISIONS.md`](./docs/DECISIONS.md), and the target subsystem's `README.md` before changing code. After editing any doc, run `python tools/check-docs.py`; it must report 0 unresolved references.

---

## 0. Mandatory Working Rules & Development Stage Policy (READ FIRST)

1. Read a file before calling or changing anything in it. Never assume a function or type exists.
2. Tests go through public interfaces only.
3. When a test fails, say whether the code or the test is wrong before touching either.
4. Any change that makes a doc wrong or incomplete updates that doc in the same session.

`inventia` is pre-release with **no users and no data to preserve**:

- **No backward compatibility.** Do not keep legacy code paths, legacy file formats (`.infinia`, `.pcraft`, legacy `.inv` JSON workspaces, flat JSON server configs), legacy wire requests, v1 script outputs, migration shims, or "fallback to old behaviour" branches. Delete them.
- Bump `WIRE_PROTOCOL_VERSION`, `CLOUD_PROTOCOL_VERSION`, or `inventia-vault` `SCHEMA_VERSION` freely when formats change; old data is refused loudly, never migrated.
- One correct code path beats a new path plus a fallback. If a fallback exists only because the new path is incomplete, finish the new path.
- Leave the tree compiling (`cargo check --workspace --all-targets`) whenever you stop working, even mid-task.
- UI checks: verify behavior through the command layer and state
dumps, not screenshots. Screenshots only for visual appearance, at
1280x720 or a cropped region, taken in a subagent that returns a
text verdict. At most one before and one after per change.
---

## 1. Tech Stack Lock (Non-Negotiable)

- **Core Language**: Rust workspace (`2024` edition; `#![forbid(unsafe_code)]` across `inventia-log`, `inventia-math`, `inventia-protocol`, `inventia-vault`, `inventia-script`, `inventia-fea`, `inventia-server`, `inventia-render`, `inventia-client-core`, `inventia-assistant`, and `inventia-client`; `#![deny(unsafe_code)]` in `crates/kernel/src/lib.rs` with `#![allow(unsafe_code)]` isolated in `crates/kernel/src/occt_ffi.rs` and its submodule).
- **GPU Viewport**: `wgpu` + **WGSL** (`crates/render`), reversed-Z `Depth32Float` (`CompareFunction::GreaterEqual`, clear `0.0`), negative opaque face depth bias (`-2, -1.5`), 4x MSAA, retained instanced `GpuScene` arenas, and dynamic overlays.
- **CAD Source of Truth**:
  1. **Parametric Geometry Kernel (CPU, `f64`)**: Feature graph, Levenberg-Marquardt 2D sketch solver, 6-DOF assembly solver (`inventia-math`), and exact B-Rep evaluation via the OpenCASCADE C++17 FFI bridge (`inventia-kernel`).
  2. **Content-Addressed Storage (`inventia-vault`)**: SQLite (WAL) blake3 Merkle DAG (`Commit -> Tree -> Tab -> Feature`), 3-way item-level merges, Argon2id accounts/sessions, teams, and document ACLs.
- **Client/Node/Hub Wire Protocol**: Length-prefixed (`MAX_FRAME_BYTES = 1 GiB`) Bincode TCP RPC (`ClientRequest` / `ServerResponse`, `CloudRequest` / `CloudResponse`, `SyncRequest` / `SyncResponse`) with `SharedMesh` stub deduplication and `PartAppearanceUpdated` / `InstancePosesUpdated` delta packets.
- **UI Shell**: Immediate-mode `egui` + `winit` in `inventia-client` talking to the local `inventia-server` node over TCP (`127.0.0.1:7878`).

---

## 2. Coordinate, Unit & GPU Layout Laws

1. **Coordinate Frame**: Right-handed, **`+Z` Up** everywhere (`PlaneFrame3`, `WORLD_UP_F64 = DVec3::Z`, sketch planes, assembly mates, `OrbitCamera`). Never use `+Y` up.
2. **Units**:
   - Length: `mm`.
   - Angle: Solver internals and `OcctShape::transform` use `rad`; wire/UI fields named `*_deg` (`angle_deg`, `rotation_deg`, `tilt_u_deg`, `tilt_v_deg`), `DimensionKind::Angle`, and `eval_cad_expression(..., default_is_angle = true)` use **degrees**. Check the target type/function signature before passing angles.
3. **Parametric Expressions & Variables**:
   - Variables use `#var_name` syntax. Expressions support implicit contextual unit inheritance (`"5+15mm"` -> `20mm`).
4. **WGSL Host-Shared Struct Alignment (`#[repr(C)]` + `bytemuck::{Pod, Zeroable}`)**:
   - **BANNED**: Bare `[f32; 3]` or `glam::Vec3` inside `uniform` or `storage` structs.
   - **REQUIRED**: Pack 3-vectors with a scalar companion into `[f32; 4]` and enforce `const _: () = assert!(core::mem::size_of::<T>() % 16 == 0);` (`GpuCameraUniform` = 128 B, `GpuMeshVertex` = 48 B, `GpuPointSprite` = 48 B, `GpuLineVertex` = 32 B, `GpuInstanceRecord` = 96 B, `GpuSelectionUniform` = 2064 B).

---

## 3. Hard Architectural Bans ("DO NOT BUILD")

- **NO Pure-SDF CAD Authoring**: SDFs cannot export analytic `STEP` or planar `DXF` files, nor preserve persistent `FaceId`/`EdgeId` selections.
- **NO Raw B-Rep Meshes in Version Control**: Vault commits store lightweight canonicalized JSON feature/tab/tree objects (`inventia-vault`), never tessellated meshes.
- **NO Synchronous Heavy Compute on the Render Thread**: Keep kernel rebuilds and hub sync off the UI thread; coalesce previews (`rpc.set_preview`) and drag frames (`AssemblyDragSync`).
- **NO Unsupported Emoji / Non-ASCII Icons in egui Widgets**: Default `egui` fonts render emoji as blank tofu (`▯`). Use ASCII or supported mathematical symbols (`±`, `Ø`, `°`, `×`, `▲`, `▼`).
- **NO MSVC Linker Staging Violations**: Never bypass `crates/kernel/build.rs` staging into `$OUT_DIR/occt_bin`; doing so triggers `LNK1181: cannot open input file 'TKernel.lib'`.

---

## 4. Repository Layout, Crate Map & Subsystem READMEs

Shared libraries live in `crates/`; shipped binaries live in `apps/`. Apps depend on crates, and a crate never depends on an app. Package and binary names keep the `inventia-` prefix; folder names drop it.

```
crates/   log, math, protocol (types shared by client + server: wire, permissions, document format), kernel, render, vault, script, fea, client (client logic without a UI, builds for wasm32), assistant (AI tools and chat), studio (the user interface, shared by desktop and web)
apps/     desktop (inventia-client), server (inventia-server: node + --hub + --gateway), web (inventia-web, wasm32), mcp (inventia-mcp, MCP over stdio)
deploy/   OCCT setup (Windows prebuilt SDK, Linux source build), release ZIP, NSIS installer, Linux AppImage + tar.gz, web build, version.json manifest (Python)
docs/     architecture.md, PROJECT.md
tools/    check-docs.py (doc reference checker)
assets/   logo SVG and .ico (used by crates/studio and apps/desktop)
```

| Package (folder) | Responsibility | README |
| :--- | :--- | :--- |
| `inventia-log` (`crates/log`) | Log files of every program (times, renewal at 10 MB), crash reports, unfinished runs | [`crates/log/README.md`](./crates/log/README.md) |
| `inventia-math` (`crates/math`) | `+Z` frames, `eval_cad_expression`, LM 2D sketch solver, planar loops, 6-DOF assembly solver, GPU POD structs | [`crates/math/README.md`](./crates/math/README.md) |
| `inventia-protocol` (`crates/protocol`) | Framed TCP RPC, `DocumentSnapshot`, `SharedMesh`, mate anchors, datum display, `#var` rewrites, cloud/sync DTOs, `Permissions`, `DocumentState` | [`crates/protocol/README.md`](./crates/protocol/README.md) |
| `inventia-kernel` (`crates/kernel`) | OpenCASCADE `8.0.2` C++17 FFI, `$OUT_DIR/occt_bin` staging, B-Rep features, custom-script op-lists, `STEP`/`DXF` | [`crates/kernel/README.md`](./crates/kernel/README.md) |
| `inventia-vault` (`crates/vault`) | SQLite Merkle DAG store, Argon2id auth, teams, ACLs, 3-way item merge, salted `IdAllocator` | [`crates/vault/README.md`](./crates/vault/README.md) |
| `inventia-script` (`crates/script`) | Embedded `inventia_fs` op-list runtime and external `python -I` runner for native Python custom scripts | [`crates/script/README.md`](./crates/script/README.md) |
| `inventia-fea` (`crates/fea`) | Pure-Rust tetrahedral meshing (surface remesh + conforming Delaunay, TET10) and linear static FEA (fixtures, loads, contacts, `faer` sparse Cholesky) | [`crates/fea/README.md`](./crates/fea/README.md) |
| `inventia-render` (`crates/render`) | `wgpu` MSAA 4x reversed-Z viewport, `OrbitCamera`, `RetainedScene`/`GpuScene`, overlays, BVH & CPU picking | [`crates/render/README.md`](./crates/render/README.md) ([Part 1](./crates/render/docs/pipeline-and-scene/README.md), [Part 2](./crates/render/docs/overlays-and-picking/README.md)) |
| `inventia-client-core` (`crates/client`) | Platform-neutral client logic shared by the desktop and web apps (RPC queue behind a `Transport` trait, `MeshStore`, `CloudState`, selection, sketch refs, `#var` helpers); builds for `wasm32` | [`crates/client/README.md`](./crates/client/README.md) |
| `inventia-server` (`apps/server`) | `ServerEngine` & `MeshLedger`, local `Node`/`DocSession`/`SyncManager`/`xref`, and `--hub` collaboration server | [`apps/server/README.md`](./apps/server/README.md) ([Engine](./apps/server/docs/engine/README.md), [Node](./apps/server/docs/node/README.md), [Hub](./apps/server/src/hub/README.md)) |
| `inventia-studio` (`crates/studio`) | The whole user interface (`winit` + `egui` + `wgpu`): viewport, sketcher, trees/inspectors, dialogs/variables, collab UI; one code base for desktop and browser, differences only in `platform.rs` | [`crates/studio/README.md`](./crates/studio/README.md) ([Part 1](./crates/studio/docs/shell-and-viewport/README.md), [Part 2](./crates/studio/docs/sketcher/README.md), [Part 3](./crates/studio/docs/studio-panels/README.md), [Part 4](./crates/studio/docs/dialogs-and-variables/README.md), [Part 5](./crates/studio/src/collab/README.md)) |
| `inventia-client` (`apps/desktop`) | Desktop program: command line, log, icon; runs `inventia_studio::run_desktop` | [`crates/studio/README.md`](./crates/studio/README.md) |
| `inventia-web` (`apps/web`) | Browser program (WebAssembly; WebGPU, WebGL2 fallback): the same interface on a canvas, one instance and gateway connection per browser tab (sign-in, reconnect) | [`apps/web/README.md`](./apps/web/README.md) |
| `inventia-assistant` (`crates/assistant`) | CAD tools for AI agents (shared by the MCP server and the chat) and the "AI chat" engine: providers (Claude, OpenAI, Gemini, OpenRouter, Ollama, LM Studio), keys in the credential store, script approval | [`crates/assistant/README.md`](./crates/assistant/README.md) |
| `inventia-mcp` (`apps/mcp`) | MCP server over stdin/stdout; a loopback client of the local node acting as its signed-in user; edits / scripts / exports off by default | [`apps/mcp/README.md`](./apps/mcp/README.md) |
| `deploy` | Python 3 (standard library) scripts for OCCT `8.0.2` setup (SHA-256 pinned), release ZIP, NSIS installer, Linux AppImage + tar.gz, `build_web.py`, and `version.json` packaging | [`deploy/README.md`](./deploy/README.md) |

---

## 5. Build, Test & Run Commands

```powershell
# 1. Fetch prebuilt OpenCASCADE 8.0.2 SDK on Windows, or build it from source on Linux x64 (cmake + C++17; CI: .github/workflows/linux.yml)
python deploy/setup_occt.py

# 2. Type-check and run workspace tests (and check doc references after doc edits)
python tools/check-docs.py
cargo check --workspace --all-targets
cargo test --workspace

# 3. Launch native CAD client (auto-spawns inventia-server node on 127.0.0.1:7878 if not running;
#    the server binary must be built next to it, so build both)
cargo build --release -p inventia-server
cargo run --release -p inventia-client

# 4. Launch standalone node or collaboration hub
cargo run --release -p inventia-server
cargo run --release -p inventia-server -- --hub --bind 0.0.0.0:7979 --data .\inventia_hub

# 5. Server TOML configuration (precedence: defaults < file < INVENTIA_* env < flags; invalid config exits 2)
cargo run --release -p inventia-server -- --print-default-config > inventia-server.toml
cargo run --release -p inventia-server -- --config inventia-server.toml
```
