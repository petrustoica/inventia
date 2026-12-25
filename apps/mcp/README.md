# `inventia-mcp` (`apps/mcp`)

Model Context Protocol server: lets an AI agent (any MCP client) read and edit Inventia documents through the local node, with the node's own permission checks. Binary `src/main.rs` plus a library (`src/lib.rs`, `#![forbid(unsafe_code)]`).

## Security model
- **Off by default**: nothing starts it (the node, the desktop and the installer do not); an MCP client launches it as a child process. Inside it, tools that change anything are off unless the operator passes `--allow-edits` (edits), `--allow-scripts` (new Python code, not sandboxed) or `--export-dir <dir>` (exports, written only inside that folder).
- **stdio only**: JSON-RPC 2.0 on stdin / stdout, one message per line (at most `MAX_MESSAGE_BYTES`, 16 MiB). It never listens on a socket, so it adds no network exposure. Diagnostics go to stderr.
- **Local node only**: `--node` (default `DEFAULT_SERVER_ADDR`, `127.0.0.1:7878`) must resolve to loopback addresses only (`tools::check_loopback`; anything else exits 2). It never spawns a node. As a loopback client it acts as the node's signed-in user (like the desktop on the same computer).
- **The node decides**: every request goes through the node's `validate()`, view / edit / export permission checks and the read-only gate of versions, commits and view-only shares (`apps/server/src/node.rs` `handle_engine_request`). The MCP server only adds refusals on top, never permissions:
  - mutating tools are refused while the open target is view-only (`DocumentOpened::read_only`, `DocumentSnapshot::read_only`);
  - new Python code is sent only by `add_script` with `--allow-scripts`; `FeatureNode::ImportStep` (reads local files) is never sent;
  - the only `CloudRequest`s it sends are `ListDocuments`, `OpenDocument`, `CreateDocument` on this computer and, for the open document, `ListVersions`, `GetHistory`, `CreateVersionAt`, `PreviewMerge` and `Merge`: no other vault document management (share, rename, trash, accounts, remotes, teams).

## Tools (`inventia_assistant::tools`, [`crates/assistant`](../../crates/assistant/README.md))
The "AI chat" of the desktop uses the same tools.
Reading: node permission VIEW. Editing: `--allow-edits`, not view-only, then the node's EDIT check and `validate()`.

| Tool | What it does | Kind |
| :--- | :--- | :--- |
| `list_documents`, `open_document` | find and open a document (branch, named version or commit) | read |
| `wait` | the result of a call that answered "still computing"; `cancel: true` stops it and nothing is changed | read |
| `get_snapshot` | tabs, features (one line each; `feature_ids` gives the JSON for `upsert_feature`), parts with size and mass, variables, the cut list of frames, instances, mates, drawing or study results, rebuild error | read |
| `get_geometry` | search faces and edges by kind, type, direction, size, place, part, `made_by` feature (`find.rs`); answers with reference strings | read |
| `measure`, `check_overlaps` | distances and angles between faces, edges, points and bodies; bodies that go into each other or are closer than a clearance (`measure.rs`, node request `InspectBodies` on the exact shapes) | read |
| `batch` | many edits in one call and one undo step (`batch.rs`) | edit |
| `view` | PNG picture (`picture.rs`, drawn in bands on several threads; who follows the agent in the app sees the same place): direction, section, highlighted faces / edges, sketches | read |
| `create_document`, `create_tab` | a local document (`LOCAL_REMOTE_ID`); a Part Studio or Assembly tab | edit |
| `add_sketch` | sketch from simple shapes (`sketch.rs`), with real constraints, dimensions and `#var` sizes; answers with the regions | edit |
| `upsert_feature` | create, or change some fields of, one feature (solids, holes, lofts, surfaces, sheet metal, frames); references as strings, screws and profiles by name, defaults for left-out fields | edit |
| `delete_items`, `undo`, `redo` | features, unused variables, instances, mates; `undo` / `redo` take `steps` | edit |
| `set_folder` | folders in the tree | edit |
| `set_variables`, `set_part` | variables; name, colour, material (also one of its own: name and density are enough), visibility of parts (one undo step) | edit |
| `insert_part`, `add_mate` | assembly instances (a whole assembly as one live subassembly too); mates between faces or circular edges | edit |
| `script_api` | how to write a Python script, with examples (`crates/script/src/python/API.md`) | read |
| `add_script` | create or change a Python feature with parameters; without code only its settings change; needs `--allow-scripts` for code | edit |
| `make_drawing` | Drawing tab: third-angle views at a fitting standard scale, notes (`study.rs`) | edit |
| `simulate` | Simulation tab: fixed faces, forces, pressure, gravity; meshes, solves and answers with stress, displacement and safety factor (`study.rs`) | edit |
| `versions` | versions, branches, merge of the open document (`versions.rs`) | read (`list`) / edit |
| `export` | a file with a plain name inside `--export-dir`: `.step`, `.dxf` (flat faces or a drawing), `.pdf` (a drawing); node: EXPORT | export |

- **References**: face `"<part>/<face>"`, edge `"<part>/<edge>/<local index>"` (`geometry.rs`). They follow the kernel's ids and can change with the model; an unknown one is an error, never a guess.
- **Answers are short**: only what is needed to go on (ids, regions, changed parts, problems). `detail: true` gives everything. Lists stop at 40 rows (12 in what an edit changed) and `more` says how many there are; `get_snapshot` takes `search`, `offset` and `limit`. Instances that moved less than 0.001 mm / degree are not reported, and mates that were already bad are only counted. The answer is sent once, as text.
- **Searches instead of references**: any argument that takes a face or edge also takes `{"find": {...}}` with the filters of `get_geometry`; a list takes every match, a single place must match exactly one.
- **`batch`** runs its steps in order; `"as": "name"` lets later steps write `$name` (feature id) or `$name.part` (part id). When a step fails, all steps before it are undone, unless `keep_on_error`. `JoinUndoSteps` makes the rest one undo step. `add_script` is not allowed in it: a person reads scripts one at a time.
- **Every edit answers with `changes`**: parts added / removed / resized (volume, bounds), moved instances, mate problems, `ok`, the rebuild `error`, and a `warning` when a feature changed no part, an "Add" touched nothing, or the number of parts changed unexpectedly. `ok` is false for a failing feature, a sketch whose sizes contradict each other and mates that cannot hold. This is how an agent notices that something went wrong.
- **Nothing is ignored silently**: unknown fields, unknown parts, formulas that depend on each other in a circle (`evaluate_variables_strict`), contradictory sketch dimensions (`sketch::solve`) and variables set in an Assembly are errors. `target_parts` alone limits a feature to those parts (`merge_all: false`).
- **Sizes and positions of every shape can be formulas**: they become dimensions from the sketch origin, so the shape follows a resize. A centred `rect` keeps its centre. `polyline` points `[x, y, radius]` make round corners, `arc` with `tangent` stays smooth at its ends.
- **Rims**: a round edge's `axis` points out of the flat face around it (`geometry::rim_outward`), and `add_mate`'s `facing` uses that direction, not the arbitrary direction of the curve.
- Units: mm, `*_deg` in degrees, `+Z` up; geometry of assembly instances is in the part's own coordinates.

## Modules (`src/`)
- `config.rs`: `parse_args` -> `Cli::{Run(ToolsConfig), Help}`, `HELP`.
- `server.rs`: `McpServer::{new, handle, run}`: `initialize` (answers the client's `protocolVersion` when it is in `SUPPORTED_PROTOCOL_VERSIONS`, else the newest), `ping`, `tools/list`, `tools/call` (tool failures are results with `isError: true`, unknown tools `-32602`), notifications get no reply, no batches.

The tools, the node connection, geometry, sketches and pictures are in `crates/assistant/src/tools/`.

## Use
```powershell
cargo build --release -p inventia-mcp
# MCP client configuration (example): command = target\release\inventia-mcp.exe,
# args = ["--allow-edits", "--export-dir", "C:\\Users\\me\\inventia-exports"]
```
Claude Code: a file named .mcp.json in the project folder with `{ "mcpServers": { "inventia": { "command": "<path>/inventia-mcp.exe", "args": ["--allow-edits"] } } }`.

The desktop app (or `inventia-server`) must be running on the same computer.

## Dependencies
`inventia-assistant` (without its `chat` feature), `serde_json`, `base64`. Dev: `inventia-server` (in-process test node via `start_node`), `inventia-protocol`, `inventia-math`.

## Tests
```powershell
cargo test -p inventia-mcp
```
- `tests/stdio_tools.rs`: spawns the binary against a test node: `initialize`, `tools/list`, `list_documents` / `open_document` / `upsert_feature` / `get_snapshot` / `export`, view-only version refused, Python / STEP-import / malformed features refused, export names outside the folder refused, edits and exports off by default, non-loopback node refused (exit 2), no node = tool error, a resizable mounting plate modelled from an empty document (holes, fillet, boss, blind cut, variable, undo, reported failures), two parts mated in an assembly by faces and by hole rims, wrong results reported (`wrong_results_are_reported`), shapes that follow variables, `view` pictures, Python scripts (off by default, parameters, errors with their line, undo), `batch` (names, one undo step, nothing left after a failure), short answers, formulas in outlines and round corners, `measure` / `check_overlaps`, and one part drawn, exported, studied, versioned, branched and merged.
- Unit tests in `config.rs` (defaults, loopback check).

## Later phases (not built)
Mate references, datum names, linked parts of other documents, MCP resources, shipping the binary in the release ZIP / installer, and per-client sign-in (a token so the MCP server is not just "the node's user").
