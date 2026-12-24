# `inventia-mcp` (`apps/mcp`)

Model Context Protocol server: lets an AI agent (any MCP client) read and edit Inventia documents through the local node, with the node's own permission checks. Binary `src/main.rs` plus a library (`src/lib.rs`, `#![forbid(unsafe_code)]`).

## Security model
- **Off by default**: nothing starts it (the node, the desktop and the installer do not); an MCP client launches it as a child process. Inside it, tools that change anything are off unless the operator passes `--allow-edits` (edits) or `--export-dir <dir>` (STEP exports, written only inside that folder).
- **stdio only**: JSON-RPC 2.0 on stdin / stdout, one message per line (at most `MAX_MESSAGE_BYTES`, 16 MiB). It never listens on a socket, so it adds no network exposure. Diagnostics go to stderr.
- **Local node only**: `--node` (default `DEFAULT_SERVER_ADDR`, `127.0.0.1:7878`) must resolve to loopback addresses only (`config::check_loopback`; anything else exits 2). It never spawns a node. As a loopback client it acts as the node's signed-in user (like the desktop on the same computer).
- **The node decides**: every request goes through the node's `validate()`, view / edit / export permission checks and the read-only gate of versions, commits and view-only shares (`apps/server/src/node.rs` `handle_engine_request`). The MCP server only adds refusals on top, never permissions:
  - mutating tools are refused while the open target is view-only (`DocumentOpened::read_only`, `DocumentSnapshot::read_only`);
  - `FeatureNode::CustomScript` (Python) and `FeatureNode::ImportStep` (reads local files) are never sent;
  - the only `CloudRequest`s it sends are `ListDocuments`, `OpenDocument` and `CreateDocument` on this computer: no other vault document management (share, rename, trash, accounts, remotes, teams).

## Tools (`src/tools.rs`)
Reading: node permission VIEW. Editing: `--allow-edits`, not view-only, then the node's EDIT check and `validate()`.

| Tool | What it does | Kind |
| :--- | :--- | :--- |
| `list_documents`, `open_document` | find and open a document (branch, named version or commit) | read |
| `get_snapshot` | tabs, features (JSON for `upsert_feature`), parts with size and mass, variables, instances, mates, rebuild error | read |
| `get_geometry` | faces and edges with type, position, size, direction and their reference strings | read |
| `view` | PNG picture (`picture.rs`): direction, section, highlighted faces / edges, sketches | read |
| `create_document`, `create_tab` | a local document (`LOCAL_REMOTE_ID`); a Part Studio or Assembly tab | edit |
| `add_sketch` | sketch from simple shapes (`sketch.rs`), with real constraints, dimensions and `#var` sizes; answers with the regions | edit |
| `upsert_feature` | create, or change some fields of, one feature; references as strings, defaults for left-out fields | edit |
| `delete_items`, `undo`, `redo` | one undo step each | edit |
| `set_variables`, `set_part` | variables; name, colour, material of a part | edit |
| `insert_part`, `add_mate` | assembly instances; mates between faces or circular edges | edit |
| `export_step` | STEP file with a plain name inside `--export-dir`; node: EXPORT | export |

- **References**: face `"<part>/<face>"`, edge `"<part>/<edge>/<local index>"` (`geometry.rs`). They follow the kernel's ids and can change with the model; an unknown one is an error, never a guess.
- **Every edit answers with `changes`**: parts added / removed / resized (volume, bounds), moved instances, mate problems, `ok`, the rebuild `error`, and a `warning` when a feature changed no part, an "Add" touched nothing, or the number of parts changed unexpectedly. `ok` is false for a failing feature, a sketch whose sizes contradict each other and mates that cannot hold. This is how an agent notices that something went wrong.
- **Nothing is ignored silently**: unknown fields, unknown parts, formulas that depend on each other in a circle (`evaluate_variables_strict`), contradictory sketch dimensions (`sketch::solve`) and variables set in an Assembly are errors. `target_parts` alone limits a feature to those parts (`merge_all: false`).
- **Positions can be formulas** (`rect`, `circle`, `hole_circle`, `hole_grid`): they become dimensions from the sketch origin, so holes follow a resize. A centred `rect` keeps its centre.
- **Rims**: a round edge's `axis` points out of the flat face around it (`geometry::rim_outward`), and `add_mate`'s `facing` uses that direction, not the arbitrary direction of the curve.
- Units: mm, `*_deg` in degrees, `+Z` up; geometry of assembly instances is in the part's own coordinates.

## Modules (`src/`)
- `config.rs`: `parse_args` -> `Cli::{Run(McpConfig), Help}`, `McpConfig { node_addr, allow_edits, export_dir }`, `check_loopback`, `HELP`.
- `node.rs`: `NodeLink::connect` (TCP to a loopback node, Ping / Pong `WIRE_PROTOCOL_VERSION` check) and `NodeLink::call` (request + `Ping` barrier: every frame before the `Pong` belongs to the call; the node answers one connection in order and has no request ids).
- `tools.rs`: `TOOL_NAMES`, `tool_definitions` (JSON schemas for `tools/list`), `Tools::call`, `Output` (JSON plus PNG), `snapshot_summary`. Connects lazily on the first tool call; a broken link is dropped and the next call reconnects (the new connection has no open document).
- `server.rs`: `McpServer::{new, handle, run}`: `initialize` (answers the client's `protocolVersion` when it is in `SUPPORTED_PROTOCOL_VERSIONS`, else the newest), `ping`, `tools/list`, `tools/call` (tool failures are results with `isError: true`, unknown tools `-32602`), notifications get no reply, no batches.

- `geometry.rs`: reference strings, face / edge measurements, sketch plane of a flat face.
- `sketch.rs`: `add_sketch` shapes to `SketchData`.
- `picture.rs`: orthographic software renderer (no GPU, no window) to PNG.

## Use
```powershell
cargo build --release -p inventia-mcp
# MCP client configuration (example): command = target\release\inventia-mcp.exe,
# args = ["--allow-edits", "--export-dir", "C:\\Users\\me\\inventia-exports"]
```
Claude Code: a file named .mcp.json in the project folder with `{ "mcpServers": { "inventia": { "command": "<path>/inventia-mcp.exe", "args": ["--allow-edits"] } } }`.

The desktop app (or `inventia-server`) must be running on the same computer.

## Dependencies
`inventia-protocol`, `inventia-math`, `glam`, `serde`, `serde_json`, `png`, `base64`. Dev: `inventia-server` (in-process test node via `start_node`).

## Tests
```powershell
cargo test -p inventia-mcp
```
- `tests/stdio_tools.rs`: spawns the binary against a test node: `initialize`, `tools/list`, `list_documents` / `open_document` / `upsert_feature` / `get_snapshot` / `export_step`, view-only version refused, Python / STEP-import / malformed features refused, export names outside the folder refused, edits and exports off by default, non-loopback node refused (exit 2), no node = tool error, a resizable mounting plate modelled from an empty document (holes, fillet, boss, blind cut, variable, undo, reported failures), two parts mated in an assembly by faces and by hole rims, wrong results reported (`wrong_results_are_reported`), shapes that follow variables, `view` pictures.
- Unit tests in `config.rs` (defaults, loopback check).

## Later phases (not built)
Drawings, simulation, other exports, versions and branches of the open document, mate references, datum names, linked parts of other documents, MCP resources, shipping the binary in the release ZIP / installer, and per-client sign-in (a token so the MCP server is not just "the node's user").
