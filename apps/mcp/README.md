# `inventia-mcp` (`apps/mcp`)

Model Context Protocol server: lets an AI agent (any MCP client) read and edit Inventia documents through the local node, with the node's own permission checks. Binary `src/main.rs` plus a library (`src/lib.rs`, `#![forbid(unsafe_code)]`).

## Security model
- **Off by default**: nothing starts it (the node, the desktop and the installer do not); an MCP client launches it as a child process. Inside it, tools that change anything are off unless the operator passes `--allow-edits` (feature edits) or `--export-dir <dir>` (STEP exports, written only inside that folder).
- **stdio only**: JSON-RPC 2.0 on stdin / stdout, one message per line (at most `MAX_MESSAGE_BYTES`, 16 MiB). It never listens on a socket, so it adds no network exposure. Diagnostics go to stderr.
- **Local node only**: `--node` (default `DEFAULT_SERVER_ADDR`, `127.0.0.1:7878`) must resolve to loopback addresses only (`config::check_loopback`; anything else exits 2). It never spawns a node. As a loopback client it acts as the node's signed-in user (like the desktop on the same computer).
- **The node decides**: every request goes through the node's `validate()`, view / edit / export permission checks and the read-only gate of versions, commits and view-only shares (`apps/server/src/node.rs` `handle_engine_request`). The MCP server only adds refusals on top, never permissions:
  - mutating tools are refused while the open target is view-only (`DocumentOpened::read_only`, `DocumentSnapshot::read_only`);
  - `FeatureNode::CustomScript` (Python) and `FeatureNode::ImportStep` (reads local files) are never sent;
  - the only `CloudRequest` it sends is `OpenDocument`: no vault document management (create, share, rename, trash, accounts, remotes, teams).

## Tools (`src/tools.rs`)
| Tool | Node request | Gate |
| :--- | :--- | :--- |
| `open_document` (`doc_id`, optional one of `branch` (default `main`), `version`, `commit`) | `CloudRequest::OpenDocument` | node: VIEW |
| `get_snapshot` (optional `tab_id`) | `GetSnapshot` / `SelectTab` | node: open document |
| `upsert_feature` (`feature` = `FeatureNode` JSON; id 0 creates) | `UpsertFeature` | `--allow-edits`, not view-only, not Python / STEP import; node: EDIT, read-only, `validate()` |
| `export_step` (`file_name`, plain `.step` / `.stp` name) | `ExportStep` (path inside `--export-dir`) | `--export-dir`; node: EXPORT |

Snapshots are returned as a summary without meshes (`tools::snapshot_summary`): document, read-only flag, branch, tabs, features (full serde JSON, the same shape `upsert_feature` takes), parts (name, visibility, material, mass properties), variables, assembly instances, last rebuild error, undo / redo. Units: mm, `*_deg` fields in degrees, `+Z` up.

## Modules (`src/`)
- `config.rs`: `parse_args` -> `Cli::{Run(McpConfig), Help}`, `McpConfig { node_addr, allow_edits, export_dir }`, `check_loopback`, `HELP`.
- `node.rs`: `NodeLink::connect` (TCP to a loopback node, Ping / Pong `WIRE_PROTOCOL_VERSION` check) and `NodeLink::call` (request + `Ping` barrier: every frame before the `Pong` belongs to the call; the node answers one connection in order and has no request ids).
- `tools.rs`: `TOOL_NAMES`, `tool_definitions` (JSON schemas for `tools/list`), `Tools::call`, `snapshot_summary`. Connects lazily on the first tool call; a broken link is dropped and the next call reconnects (the new connection has no open document).
- `server.rs`: `McpServer::{new, handle, run}`: `initialize` (answers the client's `protocolVersion` when it is in `SUPPORTED_PROTOCOL_VERSIONS`, else the newest), `ping`, `tools/list`, `tools/call` (tool failures are results with `isError: true`, unknown tools `-32602`), notifications get no reply, no batches.

## Use
```powershell
cargo build --release -p inventia-mcp
# MCP client configuration (example): command = target\release\inventia-mcp.exe,
# args = ["--allow-edits", "--export-dir", "C:\\Users\\me\\inventia-exports"]
```
The desktop app (or `inventia-server`) must be running on the same computer.

## Dependencies
`inventia-protocol`, `serde`, `serde_json`; no other crates. Dev: `inventia-server` (in-process test node via `start_node`), `inventia-math`.

## Tests
```powershell
cargo test -p inventia-mcp
```
- `tests/stdio_tools.rs`: spawns the binary against a test node: `initialize`, `tools/list`, `open_document` / `upsert_feature` / `get_snapshot` / `export_step`, view-only version refused, Python / STEP-import / malformed features refused, export names outside the folder refused, edits and exports off by default, non-loopback node refused (exit 2), no node = tool error.
- Unit tests in `config.rs` (defaults, loopback check).

## Later phases (not built)
Remaining node tools (delete / reorder / rollback features, sketches, variables, tabs, assemblies and mates, drawings, simulation, undo / redo, versions and branches of the open document, other exports, `list_documents` / outline for read), MCP resources, shipping the binary in the release ZIP / installer, and per-client sign-in (a token so the MCP server is not just "the node's user").
