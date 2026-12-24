//! The CAD tools an AI agent works with, used by `inventia-mcp` and by the chat. Reading: `list_documents`, `open_document`, `get_snapshot`, `get_geometry`,
//! `view`, `script_api`. Editing (`--allow-edits`): `create_document`, `create_tab`, `add_sketch`,
//! `upsert_feature`, `delete_items`, `undo`, `redo`, `set_variables`, `set_part`,
//! `insert_part`, `add_mate`, `add_script`. Files (`--export-dir`): `export_step`.
//!
//! The node checks permissions itself (view / edit / export, read-only versions,
//! `validate()`); the gates here come first and never widen them: writes are off unless the
//! operator enabled them, a view-only document refuses edits before they leave this process,
//! file-path features are never sent, new Python code only when scripts are allowed, and the only vault requests are
//! `ListDocuments`, `OpenDocument` and creating a local document.
//!
//! Every edit answers with what changed (`changes`): parts added / removed / resized, the
//! rebuild error, and a warning when nothing changed, so an agent can tell success from failure.

use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};

use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec3};
use inventia_protocol::cloud::{
    CloudRequest, CloudResponse, DocFilter, DocScope, DocumentInfo, LOCAL_REMOTE_ID, OpenTarget, Permissions, is_valid_doc_id, is_valid_object_hash,
};
use inventia_protocol::mate_anchor::{circular_edge_anchor, circular_edge_frame_and_signature, face_frame_and_signature, infer_mate_anchor};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DEFAULT_SERVER_ADDR, DocumentSnapshot, ExtrudeMode, FeatureNode, PartBody, PartMaterial, ServerResponse, SketchPlaneRef, StudioTabKind,
};
use serde_json::{Map, Value, json};

mod geometry;
mod node;
mod picture;
mod script;
mod sketch;

use geometry::{GeomRef, parse_ref};
use node::NodeLink;

/// What the tools may do. Everything that writes is off unless asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolsConfig {
    /// Node address; loopback only ([`check_loopback`]).
    pub node_addr: String,
    /// Every tool that changes something is refused unless set.
    pub allow_edits: bool,
    /// `add_script` with code is refused unless set (scripts run without a sandbox).
    pub allow_scripts: bool,
    /// `export_step` is refused unless set; exports are written only inside this folder.
    pub export_dir: Option<PathBuf>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self { node_addr: DEFAULT_SERVER_ADDR.to_string(), allow_edits: false, allow_scripts: false, export_dir: None }
    }
}

/// The tools talk to a node on this computer only: every address `addr` resolves to must be
/// loopback (a node on another machine would need TLS and a hub sign-in).
pub fn check_loopback(addr: &str) -> Result<(), String> {
    let addrs: Vec<_> = addr.to_socket_addrs().map_err(|e| format!("bad node address {addr:?}: {e}"))?.collect();
    if addrs.is_empty() {
        return Err(format!("node address {addr:?} resolves to nothing"));
    }
    if let Some(a) = addrs.iter().find(|a| !a.ip().is_loopback()) {
        return Err(format!("node address {addr:?} ({a}) is not on this computer; only a local node is used"));
    }
    Ok(())
}

/// Names of the tools, in `tools/list` order.
pub const TOOL_NAMES: [&str; 19] = [
    "list_documents", "create_document", "open_document", "create_tab", "get_snapshot", "get_geometry", "view", "add_sketch",
    "upsert_feature", "delete_items", "undo", "redo", "set_variables", "set_part", "insert_part", "add_mate", "script_api", "add_script", "export_step",
];

/// Longest export file name accepted by `export_step`.
const MAX_EXPORT_NAME: usize = 128;

const PLANE_HELP: &str = "\"Top\" (XY, up), \"Front\" (XZ, facing -Y) or \"Right\" (YZ, facing +X); a flat face \"part/face\" from get_geometry; or the id of a Plane feature";

/// How `upsert_feature` is used (`tests/stdio_tools.rs` builds parts exactly like this).
const FEATURE_HELP: &str = r##"Create (id 0 or no id) or change (existing id) one feature of the active Part Studio and rebuild. 'feature' has one key, the kind. When changing, give only the fields that change. Left-out fields get sensible defaults; an unknown field is an error.
{"Extrude": {"sketch_id": 5, "depth_mm": 10, "mode": "New"}}: mode New = separate part, Add = join, Remove = cut. selected_regions = region indexes of the sketch; without it the whole profile is taken by the even-odd rule: a shape inside another is a hole. Positive depth goes along the plane's normal, negative goes the other way: to cut INTO a part from a sketch on its face, use a negative depth. symmetric: true = half to each side. offset_mm starts that far from the sketch plane along the normal (e.g. the floor thickness of a hollow box). depth_expr and offset_expr take formulas such as "-#height / 2". Add and Remove work on every part they touch; target_parts: [2] limits them to those parts. selected_faces: ["1/3"] extrudes flat faces instead of a sketch.
{"Revolve": {"sketch_id": 5, "axis": "SketchV", "angle_deg": 360}}: axis SketchU, SketchV (the sketch's own x / y axis), WorldX, WorldY, WorldZ or {"SketchLine": {"sketch_id": 5, "curve_id": 3}}. The profile must lie on one side of the axis. mode, target_parts and selected_regions as for Extrude.
{"Fillet": {"edges": ["1/4/0"], "radius_mm": 2}}, {"Chamfer": {"edges": ["1/4/0"], "dist1_mm": 1}}: edges from get_geometry.
{"Sweep": {"profile_sketch_id": 5, "path_sketch_id": 6}}, {"Mirror": {"target_parts": [1], "mirror_plane": "Right", "merge": true}}, {"Boolean": {"op": "Union", "targets": [1], "tools": [2]}} (Union, Subtract, Intersect), {"Plane": {"base": "Top", "offset_mm": 20}}.
Planes (base, mirror_plane): "Top", "Front", "Right", a flat face "part/face", or a Plane feature's id. Python features are made with add_script; STEP-import features are refused. One undo step."##;

/// The `tools` array of a `tools/list` reply.
pub fn tool_definitions(cfg: &ToolsConfig) -> Value {
    let edits = if cfg.allow_edits { "" } else { " Disabled: start inventia-mcp with --allow-edits to enable it." };
    let export = match &cfg.export_dir {
        Some(d) => format!(" Files are written to {}.", d.display()),
        None => " Disabled: start inventia-mcp with --export-dir <dir> to enable it.".to_string(),
    };
    let text = |d: &str| json!({ "type": "string", "description": d });
    let number = |d: &str| json!({ "type": "number", "description": d });
    let vec3 = |d: &str| json!({ "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3, "description": d });
    let ids = |d: &str| json!({ "type": "array", "items": { "type": "integer" }, "description": d });
    let tool = |name: &str, title: &str, description: String, properties: Value, required: &[&str], read_only: bool| {
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
            "annotations": { "readOnlyHint": read_only, "openWorldHint": false },
        })
    };
    let mate_side = json!({
        "type": "object",
        "properties": {
            "instance_id": { "type": "integer" },
            "at": text("A flat or cylindrical face \"part/face\", or a circular edge \"part/edge/n\" (a hole's rim), from get_geometry.")
        },
        "required": ["instance_id", "at"],
        "additionalProperties": false
    });
    Value::Array(vec![
        tool(
            "list_documents",
            "List documents",
            "Documents you may open (on this computer and on connected servers, without the trash), with the doc_id that open_document takes.".into(),
            json!({ "search": text("Case-insensitive text in name, description or owner (default: all).") }),
            &[],
            true,
        ),
        tool(
            "create_document",
            "Create document",
            format!("Create an empty document on this computer and open it. It starts with one Part Studio.{edits}"),
            json!({ "name": text("Document name."), "description": text("Optional description.") }),
            &["name"],
            false,
        ),
        tool(
            "open_document",
            "Open document",
            "Open a document and make it the target of the other tools: the branch head (editable when you may edit) or, read-only, a named version or a commit.".into(),
            json!({
                "doc_id": text("Document id, from list_documents."),
                "branch": text("Branch to open (default \"main\")."),
                "version": text("Named version to open read-only (instead of a branch)."),
                "commit": text("64-hex commit hash to open read-only (instead of a branch).")
            }),
            &["doc_id"],
            true,
        ),
        tool(
            "create_tab",
            "Create tab",
            format!("Add a tab and switch to it. Parts are modelled in a PartStudio and put together in an Assembly.{edits}"),
            json!({ "name": text("Tab name."), "kind": { "type": "string", "enum": ["PartStudio", "Assembly"] } }),
            &["name", "kind"],
            false,
        ),
        tool(
            "get_snapshot",
            "Get snapshot",
            "The active tab (or tab_id, which becomes active): tabs, features in order (the JSON upsert_feature takes), parts with size and mass, variables, assembly instances and mates, and the rebuild error if a feature failed.".into(),
            json!({ "tab_id": { "type": "integer", "minimum": 0, "description": "Tab to switch to first (ids from 'tabs')." } }),
            &[],
            true,
        ),
        tool(
            "get_geometry",
            "Get faces and edges",
            format!("Faces and edges of the parts, with position, size and direction, and the reference strings other tools take (\"part/face\", \"part/edge/n\"). At most {} of each per part, largest first. References can change when the model does: call this again after an edit. In an Assembly, coordinates are the part's own. Bounds come from the display mesh: up to 0.1 mm small on curved parts, exact on flat ones.", geometry::MAX_LISTED),
            json!({ "part_ids": ids("Only these parts (default: all).") }),
            &[],
            true,
        ),
        tool(
            "view",
            "Look at the model",
            "A picture of the visible parts (and sketches), fitted to the frame. Look at your work after each important step. Highlight faces or edges to check a reference before using it, and use a section to see inside.".into(),
            json!({
                "from": { "type": "string", "enum": ["iso", "iso_back", "iso_below", "front", "back", "left", "right", "top", "bottom"], "description": "Where you look from (default iso: from the front right, above)." },
                "part_ids": ids("Only these parts (default: all visible)."),
                "highlight": { "type": "array", "items": { "type": "string" }, "description": "Faces / edges to colour, e.g. [\"1/3\", \"1/4/0\"]." },
                "section": { "type": "object", "properties": { "axis": { "type": "string", "enum": ["x", "y", "z"] }, "at_mm": number("Position of the cut on that axis.") }, "required": ["axis", "at_mm"], "additionalProperties": false, "description": "Cut the model open; the half nearer to you is removed." },
                "sketches": { "type": "boolean", "description": "true = draw every visible sketch, false = none (default: those no feature uses yet)." }
            }),
            &[],
            true,
        ),
        tool(
            "add_sketch",
            "Draw a sketch",
            format!("Create a sketch from simple shapes, or redraw the one with sketch_id. Answers with its closed regions, whose indexes Extrude and Revolve take: a shape inside another makes a region with a hole plus the inner region. {}{edits}", sketch::SHAPES_HELP),
            json!({
                "name": text("Sketch name."),
                "plane": { "type": "string", "description": format!("{PLANE_HELP}. On a face, x / y start at the face's plane origin, returned as 'frame'.") },
                "shapes": { "type": "array", "items": { "type": "object" }, "minItems": 1 },
                "sketch_id": { "type": "integer", "description": "Existing sketch to replace (keeps its name and plane unless given)." }
            }),
            &["shapes"],
            false,
        ),
        tool(
            "upsert_feature",
            "Create or change a feature",
            format!("{FEATURE_HELP}{edits}"),
            json!({ "feature": { "type": "object", "description": "One feature, e.g. {\"Extrude\": {...}}." } }),
            &["feature"],
            false,
        ),
        tool(
            "delete_items",
            "Delete",
            format!("Delete features (with everything built on them), assembly instances or mates of the active tab, in one undo step.{edits}"),
            json!({ "feature_ids": ids("Feature ids."), "instance_ids": ids("Assembly instance ids."), "mate_ids": ids("Mate ids.") }),
            &[],
            false,
        ),
        tool("undo", "Undo", format!("Undo the last change of the active tab, whoever made it.{edits}"), json!({}), &[], false),
        tool("redo", "Redo", format!("Redo the last undone change.{edits}"), json!({}), &[], false),
        tool(
            "set_variables",
            "Set variables",
            format!("Create or change variables of the active Part Studio. Use them as #name in sizes, so the design can be resized later. Everything that uses them rebuilds.{edits}"),
            json!({ "variables": { "type": "array", "minItems": 1, "items": { "type": "object", "properties": {
                "name": text("Name without #."),
                "expression": text("Value, e.g. \"40mm\", \"30deg\" or \"#width / 2\"."),
                "is_angle": { "type": "boolean", "description": "Degrees instead of mm (default false)." }
            }, "required": ["name", "expression"], "additionalProperties": false } } }),
            &["variables"],
            false,
        ),
        tool(
            "set_part",
            "Name, colour, material",
            format!("Set a part's name, colour or material. Materials: {}.{edits}", PartMaterial::library().iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")),
            json!({ "part_id": { "type": "integer" }, "name": text("New name."), "color": text("\"#rrggbb\"."), "material": text("Material name from the list.") }),
            &["part_id"],
            false,
        ),
        tool(
            "insert_part",
            "Insert part",
            format!("Put a part of a Part Studio into the active Assembly, or move an existing instance (instance_id). Ground the first one, then position the others with add_mate.{edits}"),
            json!({
                "tab_id": { "type": "integer", "description": "Part Studio tab the part comes from." },
                "part_id": { "type": "integer" },
                "instance_id": { "type": "integer", "description": "Existing instance to change instead." },
                "position_mm": vec3("Position (default [0, 0, 0])."),
                "rotation_deg": vec3("Rotation about x, y, z (default none)."),
                "grounded": { "type": "boolean", "description": "Fixed in place." }
            }),
            &[],
            false,
        ),
        tool(
            "add_mate",
            "Add mate",
            format!("Connect two instances of the active Assembly at a face or hole. Fastened = no movement, Revolute = turns, Slider = slides, Cylindrical = both, Planar = flat faces stay together, Parallel = same direction.{edits}"),
            json!({
                "kind": { "type": "string", "enum": ["Fastened", "Revolute", "Slider", "Cylindrical", "Planar", "Parallel"] },
                "a": mate_side,
                "b": mate_side,
                "facing": { "type": "boolean", "description": "The two faces look at each other, like parts that touch (default true). false: both point the same way. A round edge looks the way its 'axis' in get_geometry points: out of the flat face around it, so the top rim of a box and the bottom rim of its lid face each other." },
                "offset_mm": number("Gap along the axis (default 0)."),
                "angle_deg": number("Turn about the axis (default 0)."),
                "name": text("Optional name.")
            }),
            &["kind", "a", "b"],
            false,
        ),
        tool(
            "script_api",
            "Python script reference",
            "How to write an Inventia Python script: every function, with examples. Read it before the first add_script.".into(),
            json!({}),
            &[],
            true,
        ),
        tool("add_script", "Python script", format!("{}{edits}{}", script::HELP, if cfg.allow_scripts { "" } else { " New code is disabled: the operator must allow scripts (inventia-mcp --allow-scripts)." }), script::schema(), &[], false),
        tool(
            "export_step",
            "Export STEP",
            format!("Save the active Part Studio as a STEP file.{export}"),
            json!({ "file_name": text("Plain file name ending in .step or .stp, e.g. \"bracket.step\" (no folders).") }),
            &["file_name"],
            false,
        ),
    ])
}

/// New Python code a call would run: its name and source. The chat shows it to the user first.
pub fn script_to_review(tool: &str, args: &Value) -> Option<(String, String)> {
    let code = args.get("code").and_then(Value::as_str).filter(|_| tool == "add_script")?;
    Some((args.get("name").and_then(Value::as_str).unwrap_or("Python script").to_string(), code.to_string()))
}

/// Result of a tool: JSON, plus a PNG picture for `view`.
pub struct Output {
    pub json: Value,
    pub png: Option<Vec<u8>>,
}

/// Outcome of one tool call: `Err` = message for the agent (`isError`).
pub type ToolResult = Result<Value, String>;

/// State of the tool runner across calls (one node connection, the open document).
pub struct Tools {
    cfg: ToolsConfig,
    link: Option<NodeLink>,
    /// Document bound on the current connection (a new connection starts with none).
    open_doc: Option<String>,
    /// Branch, version or commit of it that is open.
    target: Option<OpenTarget>,
    /// View-only gate: the open document (or the target opened) may not be edited.
    read_only: bool,
    /// Last snapshot seen: what an edit is compared with.
    last: Option<DocumentSnapshot>,
}

impl Tools {
    pub fn new(cfg: ToolsConfig) -> Self {
        Self { cfg, link: None, open_doc: None, target: None, read_only: false, last: None }
    }

    pub fn config(&self) -> &ToolsConfig {
        &self.cfg
    }

    pub fn set_allow_edits(&mut self, allow: bool) {
        self.cfg.allow_edits = allow;
    }

    pub fn set_allow_scripts(&mut self, allow: bool) {
        self.cfg.allow_scripts = allow;
    }

    /// Work in this document and tab (the chat's document is the one on the user's screen).
    /// Reconnects when the node was restarted.
    pub fn bind(&mut self, doc_id: &str, target: &OpenTarget, tab_id: u64) -> Result<(), String> {
        self.connect()?;
        if self.open_doc.as_deref() != Some(doc_id) || self.target.as_ref() != Some(target) {
            self.open_target(doc_id, target.clone())?;
        }
        if self.active_tab() != Some(tab_id) {
            self.snapshot_of(&ClientRequest::SelectTab { tab_id })?;
        }
        Ok(())
    }

    /// Tab the tools work in.
    pub fn active_tab(&self) -> Option<u64> {
        self.last.as_ref().map(|s| s.active_tab_id)
    }

    /// Run tool `name`. `None` = no such tool.
    pub fn call(&mut self, name: &str, args: &Value) -> Option<Result<Output, String>> {
        let json = match name {
            "view" => return Some(self.view(args)),
            "list_documents" => self.list_documents(args),
            "create_document" => self.create_document(args),
            "open_document" => self.open_document(args),
            "create_tab" => self.create_tab(args),
            "get_snapshot" => self.get_snapshot(args),
            "get_geometry" => self.get_geometry(args),
            "add_sketch" => self.add_sketch(args),
            "upsert_feature" => self.upsert_feature(args),
            "delete_items" => self.delete_items(args),
            "undo" => self.edit(&ClientRequest::Undo),
            "redo" => self.edit(&ClientRequest::Redo),
            "set_variables" => self.set_variables(args),
            "set_part" => self.set_part(args),
            "insert_part" => self.insert_part(args),
            "add_mate" => self.add_mate(args),
            "script_api" => Ok(json!({ "reference": inventia_script::runtime::SCRIPT_API_MD })),
            "add_script" => self.add_script(args),
            "export_step" => self.export_step(args),
            _ => return None,
        };
        Some(json.map(|json| Output { json, png: None }))
    }

    /// Connect to the node when there is no connection yet.
    fn connect(&mut self) -> Result<(), String> {
        if self.link.is_none() {
            self.link = Some(NodeLink::connect(&self.cfg.node_addr)?);
            self.open_doc = None;
            self.read_only = false;
            self.last = None;
        }
        Ok(())
    }

    fn node_call(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, String> {
        self.connect()?;
        let Some(link) = self.link.as_mut() else { return Err("no node connection".into()) };
        let r = link.call(req);
        if r.is_err() {
            // A broken link loses the node's binding to the open document too.
            self.link = None;
            self.open_doc = None;
        }
        r
    }

    /// `req`'s snapshot (kept as `last`), or the node's error.
    fn snapshot_of(&mut self, req: &ClientRequest) -> Result<DocumentSnapshot, String> {
        let frames = self.node_call(req)?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        let snap = last_snapshot(&frames).ok_or("the node sent no snapshot")?.clone();
        self.read_only = snap.read_only;
        self.last = Some(snap.clone());
        Ok(snap)
    }

    fn need_document(&mut self) -> Result<(), String> {
        self.connect()?;
        if self.open_doc.is_some() { Ok(()) } else { Err("No document is open: call open_document (or create_document) first".into()) }
    }

    fn may_edit(&mut self) -> Result<(), String> {
        self.edits_enabled()?;
        self.need_document()?;
        if self.read_only {
            return Err("Read-only: this document (or the version / commit opened) cannot be edited".into());
        }
        Ok(())
    }

    fn edits_enabled(&self) -> Result<(), String> {
        if self.cfg.allow_edits { Ok(()) } else { Err("Edits are disabled: the operator must start inventia-mcp with --allow-edits".into()) }
    }

    /// Current state of the open tab, from the node (another client may have changed it).
    fn current(&mut self) -> Result<DocumentSnapshot, String> {
        self.need_document()?;
        self.snapshot_of(&ClientRequest::GetSnapshot)
    }

    /// Send an edit and answer with what it changed.
    fn edit(&mut self, req: &ClientRequest) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let after = self.snapshot_of(req)?;
        Ok(json!({ "changes": changes(&before, &after), "can_undo": after.can_undo, "can_redo": after.can_redo }))
    }

    fn list_documents(&mut self, args: &Value) -> ToolResult {
        let search = str_arg(args, "search")?.unwrap_or_default().to_string();
        let filter = DocFilter { scope: DocScope::All, search, remote_id: None };
        let frames = self.node_call(&ClientRequest::Cloud(CloudRequest::ListDocuments { filter: filter.clone() }))?;
        frames
            .iter()
            .find_map(|f| match f {
                ServerResponse::Cloud(CloudResponse::Documents { filter: of, docs, offline_remotes }) if *of == filter => Some(json!({
                    "documents": docs.iter().filter(|d| !d.trashed).map(document_summary).collect::<Vec<_>>(),
                    "offline_remotes": offline_remotes,
                })),
                _ => None,
            })
            .ok_or_else(|| first_error(&frames).unwrap_or_else(|| "the node sent no document list".into()))
    }

    fn create_document(&mut self, args: &Value) -> ToolResult {
        self.edits_enabled()?;
        let name = str_arg(args, "name")?.map(str::trim).filter(|n| !n.is_empty()).ok_or("name is required")?;
        let req = CloudRequest::CreateDocument {
            name: name.to_string(),
            description: str_arg(args, "description")?.unwrap_or_default().to_string(),
            remote_id: LOCAL_REMOTE_ID.into(),
            owner: None,
        };
        let frames = self.node_call(&ClientRequest::Cloud(req))?;
        let id = frames.iter().find_map(|f| match f {
            ServerResponse::Cloud(CloudResponse::DocumentCreated(info)) => Some(info.doc_id.clone()),
            _ => None,
        });
        let id = id.ok_or_else(|| first_error(&frames).unwrap_or_else(|| "the node did not create the document".into()))?;
        self.open_document(&json!({ "doc_id": id }))
    }

    fn open_document(&mut self, args: &Value) -> ToolResult {
        let doc_id = str_arg(args, "doc_id")?.ok_or("doc_id is required")?;
        if !is_valid_doc_id(doc_id) {
            return Err(format!("{doc_id:?} is not a document id"));
        }
        let target = match (str_arg(args, "branch")?, str_arg(args, "version")?, str_arg(args, "commit")?) {
            (b, None, None) => OpenTarget::Branch(b.unwrap_or("main").to_string()),
            (None, Some(v), None) => OpenTarget::Version(v.to_string()),
            (None, None, Some(c)) if is_valid_object_hash(c) => OpenTarget::Commit(c.to_string()),
            (None, None, Some(c)) => return Err(format!("{c:?} is not a 64-hex commit hash")),
            _ => return Err("give at most one of branch, version, commit".into()),
        };
        self.open_target(doc_id, target)
    }

    fn open_target(&mut self, doc_id: &str, target: OpenTarget) -> ToolResult {
        let frames = self.node_call(&ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc_id.to_string(), target: target.clone() }))?;
        self.target = Some(target);
        let opened = frames.iter().find_map(|f| match f {
            ServerResponse::Cloud(CloudResponse::DocumentOpened { info, target, read_only }) => Some((info.clone(), target.clone(), *read_only)),
            _ => None,
        });
        let Some((info, target, read_only)) = opened else {
            return Err(first_error(&frames).unwrap_or_else(|| "the node did not open the document".into()));
        };
        self.open_doc = Some(info.doc_id.clone());
        self.read_only = read_only;
        let snapshot = last_snapshot(&frames).map(|s| {
            self.read_only |= s.read_only;
            snapshot_summary(s)
        });
        self.last = last_snapshot(&frames).cloned();
        Ok(json!({
            "document": document_summary(&info),
            "target": target,
            "read_only": self.read_only,
            "snapshot": snapshot,
        }))
    }

    fn create_tab(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let name = str_arg(args, "name")?.ok_or("name is required")?.to_string();
        let kind = match str_arg(args, "kind")? {
            Some("PartStudio") => StudioTabKind::PartStudio,
            Some("Assembly") => StudioTabKind::Assembly,
            _ => return Err("kind must be PartStudio or Assembly".into()),
        };
        let known: Vec<_> = self.current()?.tabs.iter().map(|t| t.id).collect();
        let snap = self.snapshot_of(&ClientRequest::CreateTab { name, kind })?;
        let tab_id = snap.tabs.iter().map(|t| t.id).find(|id| !known.contains(id)).ok_or("the node did not create the tab")?;
        let snap = self.snapshot_of(&ClientRequest::SelectTab { tab_id })?;
        Ok(json!({ "tab_id": tab_id, "snapshot": snapshot_summary(&snap) }))
    }

    fn get_snapshot(&mut self, args: &Value) -> ToolResult {
        self.need_document()?;
        let req = match args.get("tab_id") {
            None | Some(Value::Null) => ClientRequest::GetSnapshot,
            Some(v) => ClientRequest::SelectTab { tab_id: v.as_u64().ok_or("tab_id must be a non-negative integer")? },
        };
        Ok(snapshot_summary(&self.snapshot_of(&req)?))
    }

    fn get_geometry(&mut self, args: &Value) -> ToolResult {
        let snap = self.current()?;
        let wanted = id_list(args, "part_ids")?;
        let shown = |p: &PartBody| wanted.is_empty() || wanted.contains(&(p.part_id as u64));
        if snap.is_assembly {
            let list: Vec<Value> = snap
                .assembly_instances
                .iter()
                .filter_map(|i| instance_part(&snap, i).filter(|p| shown(p)).map(|p| json!({ "instance_id": i.instance_id, "instance": i.name, "part": geometry::describe_part(p) })))
                .collect();
            return Ok(json!({ "instances": list }));
        }
        Ok(json!({ "parts": snap.parts.iter().filter(|p| shown(p)).map(geometry::describe_part).collect::<Vec<_>>() }))
    }

    fn view(&mut self, args: &Value) -> Result<Output, String> {
        let snap = self.current()?;
        let from = str_arg(args, "from")?.unwrap_or("iso");
        let dir = picture::direction(from).ok_or_else(|| format!("unknown direction {from:?}"))?;
        let wanted = id_list(args, "part_ids")?;
        let (mut faces, mut edges) = (Vec::new(), Vec::new());
        for v in args.get("highlight").and_then(Value::as_array).into_iter().flatten() {
            match parse_ref(v.as_str().ok_or("highlight takes reference strings")?)? {
                GeomRef::Face { part, face } => faces.push((part, face)),
                GeomRef::Edge { part, edge, local } => edges.push((part, edge, local)),
            }
        }
        let bodies: Vec<&PartBody> = snap.parts.iter().chain(snap.part_catalog.iter().filter(|_| snap.is_assembly).map(|c| &c.part)).collect();
        let gone = faces.iter().find(|(p, f)| !bodies.iter().any(|b| b.part_id == *p && b.mesh.faces.iter().any(|x| x.face_id == *f))).map(|(p, f)| format!("{p}/{f}"));
        let gone = gone.or_else(|| {
            let has = |b: &PartBody, e: &(u32, u32, u32)| b.part_id == e.0 && b.mesh.edges.iter().any(|x| (x.edge_id, x.local_edge_index) == (e.1, e.2));
            edges.iter().find(|e| !bodies.iter().any(|b| has(b, e))).map(|(p, e, n)| format!("{p}/{e}/{n}"))
        });
        if let Some(r) = gone {
            return Err(format!("{r} does not exist (any more): references change when the model does, call get_geometry again"));
        }
        let section = match args.get("section") {
            None | Some(Value::Null) => None,
            Some(s) => Some(picture::Section {
                axis: match s.get("axis").and_then(Value::as_str) {
                    Some("x") => DVec3::X,
                    Some("y") => DVec3::Y,
                    Some("z") => DVec3::Z,
                    _ => return Err("section.axis must be x, y or z".into()),
                },
                at: s.get("at_mm").and_then(Value::as_f64).ok_or("section.at_mm must be a number")?,
            }),
        };
        let item = |part, place| {
            let part: &PartBody = part;
            picture::Item {
                part,
                place,
                faces: faces.iter().filter(|f| f.0 == part.part_id).map(|f| f.1).collect(),
                edges: edges.iter().filter(|e| e.0 == part.part_id).map(|e| (e.1, e.2)).collect(),
            }
        };
        let shown = |p: &PartBody| if wanted.is_empty() { p.visible } else { wanted.contains(&(p.part_id as u64)) };
        let items: Vec<picture::Item> = if snap.is_assembly {
            snap.assembly_instances
                .iter()
                .filter(|i| i.visible)
                .filter_map(|i| {
                    let p = instance_part(&snap, i).filter(|p| wanted.is_empty() || shown(p))?;
                    let [rx, ry, rz] = i.rotation_deg.map(f64::to_radians);
                    let r = glam::DMat3::from_euler(glam::EulerRot::XYZ, rx, ry, rz);
                    let t = DVec3::from_array(i.translation_mm);
                    Some(item(p, Box::new(move |v| r * v + t)))
                })
                .collect()
        } else {
            snap.parts.iter().filter(|p| shown(p)).map(|p| item(p, Box::new(|v| v))).collect()
        };
        let with_sketches = args.get("sketches").and_then(Value::as_bool);
        let used = |id: u64| {
            snap.features.iter().any(|f| match f {
                FeatureNode::Extrude(e) => e.sketch_id == id,
                FeatureNode::Revolve(r) => r.sketch_id == id,
                FeatureNode::Sweep(s) => s.profile_sketch_id == id || s.path_sketch_id == id,
                _ => false,
            })
        };
        let sketches: Vec<_> = snap
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Sketch(s) if s.visible && with_sketches.unwrap_or_else(|| !used(s.id)) => Some(s),
                _ => None,
            })
            .collect();
        let pic = picture::draw(&items, &sketches, dir, section, PICTURE_SIZE)?;
        let json = json!({ "from": from, "picture_width_mm": geometry::r(pic.width_mm), "parts_shown": items.len(), "last_error": snap.last_error });
        Ok(Output { json, png: Some(pic.png) })
    }

    fn add_sketch(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let shapes = args.get("shapes").and_then(Value::as_array).ok_or("shapes is required")?;
        let id = args.get("sketch_id").and_then(Value::as_u64).unwrap_or(0);
        let old = before.features.iter().find_map(|f| match f {
            FeatureNode::Sketch(s) if s.id == id => Some(s),
            _ => None,
        });
        if id != 0 && old.is_none() {
            return Err(format!("there is no sketch {id} in this tab"));
        }
        let plane = match (args.get("plane"), old) {
            (Some(p), _) if !p.is_null() => plane_arg(&before, p)?,
            (_, Some(o)) => o.plane.clone(),
            _ => return Err(format!("plane is required: {PLANE_HELP}")),
        };
        let name = str_arg(args, "name")?.map(str::to_string).or(old.map(|o| o.name.clone())).unwrap_or_else(|| free_name(&before, "Sketch"));
        let vars: Vec<(String, f64)> = before.variables.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
        let mut sketch = sketch::build(id, name, plane, shapes, &vars)?;
        sketch::solve(&mut sketch, &vars)?;
        let ends = sketch::open_ends(&sketch);
        let mut out = self.send_feature(&before, FeatureNode::Sketch(sketch))?;
        if out["feature"]["Sketch"]["regions"].as_array().is_some_and(Vec::is_empty) {
            out["warning"] = json!(format!("The sketch has no closed shape, so it can only be a sweep path. Loose ends: {ends:?}"));
        }
        Ok(out)
    }

    fn upsert_feature(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let raw = args.get("feature").and_then(Value::as_object).ok_or("feature is required, e.g. {\"Extrude\": {...}}")?;
        let mut feature = complete_feature(&before, raw)?;
        match &mut feature {
            FeatureNode::Sketch(s) => {
                let vars: Vec<(String, f64)> = before.variables.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
                sketch::solve(s, &vars)?;
            }
            FeatureNode::CustomScript(_) => return Err("Python features are made and changed with add_script".into()),
            FeatureNode::ImportStep(_) => return Err("STEP import features read files on this computer and cannot be created by an agent".into()),
            _ => {}
        }
        self.send_feature(&before, feature)
    }

    fn send_feature(&mut self, before: &DocumentSnapshot, feature: FeatureNode) -> ToolResult {
        let asked = feature.id();
        let after = self.snapshot_of(&ClientRequest::UpsertFeature { feature })?;
        let known = |id| before.features.iter().any(|f| f.id() == id);
        let made = after.features.iter().rev().find(|f| if asked != 0 { f.id() == asked } else { !known(f.id()) });
        Ok(json!({
            "feature_id": made.map(FeatureNode::id),
            "feature": made.map(feature_summary),
            "changes": changes(before, &after),
        }))
    }

    fn delete_items(&mut self, args: &Value) -> ToolResult {
        let (feature_ids, instance_ids, mate_ids) = (id_list(args, "feature_ids")?, id_list(args, "instance_ids")?, id_list(args, "mate_ids")?);
        if feature_ids.is_empty() && instance_ids.is_empty() && mate_ids.is_empty() {
            return Err("give feature_ids, instance_ids or mate_ids".into());
        }
        self.may_edit()?;
        let snap = self.current()?;
        let missing = |ids: &[u64], known: Vec<u64>| ids.iter().find(|id| !known.contains(id)).copied();
        let unknown = missing(&feature_ids, snap.features.iter().map(FeatureNode::id).collect())
            .or(missing(&instance_ids, snap.assembly_instances.iter().map(|i| i.instance_id).collect()))
            .or(missing(&mate_ids, snap.assembly_mates.iter().map(|m| m.id).collect()));
        if let Some(id) = unknown {
            return Err(format!("nothing with id {id} in this tab; nothing was deleted"));
        }
        self.edit(&ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, folder_ids: vec![], connector_ids: vec![] })
    }

    fn set_variables(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let snap = self.current()?;
        if snap.is_assembly {
            return Err("the active tab is an Assembly, and variables belong to a Part Studio: select it with get_snapshot(tab_id) first".into());
        }
        let mut variables = snap.variables;
        for v in args.get("variables").and_then(Value::as_array).ok_or("variables is required")? {
            let name = str_arg(v, "name")?.unwrap_or_default().trim_start_matches('#').to_string();
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || name.starts_with(|c: char| c.is_ascii_digit()) {
                return Err(format!("{name:?} is not a variable name (letters, digits and _, not starting with a digit)"));
            }
            if let Some(k) = v.as_object().and_then(|o| o.keys().find(|k| !["name", "expression", "is_angle"].contains(&k.as_str()))) {
                return Err(format!("unknown field {k:?}; a variable takes name, expression and is_angle"));
            }
            let expression = str_arg(v, "expression")?.ok_or("expression is required")?.to_string();
            let is_angle = v.get("is_angle").and_then(Value::as_bool);
            match variables.iter_mut().find(|x| x.name == name) {
                Some(x) => {
                    x.expression = expression;
                    x.is_angle = is_angle.unwrap_or(x.is_angle);
                }
                None => variables.push(inventia_math::StudioVariable { name, expression, value_mm: 0.0, is_angle: is_angle.unwrap_or(false), configurable: false }),
            }
        }
        // Check the formulas here: the node would keep the last value without a word.
        inventia_math::evaluate_variables_strict(&mut variables)?;
        let mut out = self.edit(&ClientRequest::UpsertVariables { variables })?;
        out["variables"] = to_json(&self.last.as_ref().map(|s| &s.variables));
        Ok(out)
    }

    fn set_part(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let part_id = args.get("part_id").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok()).ok_or("part_id is required")?;
        if !self.current()?.parts.iter().any(|p| p.part_id == part_id) {
            return Err(format!("there is no part {part_id} in this tab"));
        }
        let mut requests = Vec::new();
        if let Some(name) = str_arg(args, "name")? {
            requests.push(ClientRequest::RenamePart { part_id, name: name.to_string() });
        }
        if let Some(c) = str_arg(args, "color")? {
            let hex = c.strip_prefix('#').filter(|h| h.len() == 6).and_then(|h| u32::from_str_radix(h, 16).ok()).ok_or("color must be \"#rrggbb\"")?;
            let ch = |shift: u32| ((hex >> shift) & 255) as f32 / 255.0;
            requests.push(ClientRequest::SetPartColor { part_ids: vec![part_id], color_rgba: [ch(16), ch(8), ch(0), 1.0] });
        }
        if let Some(m) = str_arg(args, "material")? {
            let material = PartMaterial::library().into_iter().find(|x| x.name.eq_ignore_ascii_case(m)).ok_or_else(|| format!("unknown material {m:?}"))?;
            requests.push(ClientRequest::SetPartMaterial { part_ids: vec![part_id], material: Some(material) });
        }
        if requests.is_empty() {
            return Err("give name, color or material".into());
        }
        for r in &requests {
            if let Some(e) = first_error(&self.node_call(r)?) {
                return Err(e);
            }
        }
        let snap = self.current()?;
        Ok(json!({ "part": snap.parts.iter().find(|p| p.part_id == part_id).map(part_summary) }))
    }

    fn insert_part(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        if !before.is_assembly {
            return Err("the active tab is not an Assembly: select one with get_snapshot or make one with create_tab".into());
        }
        let mut instance = match args.get("instance_id").and_then(Value::as_u64) {
            Some(id) => before.assembly_instances.iter().find(|i| i.instance_id == id).cloned().ok_or_else(|| format!("there is no instance {id}"))?,
            None => {
                let tab = args.get("tab_id").and_then(Value::as_u64).ok_or("tab_id and part_id are required")?;
                let part = args.get("part_id").and_then(Value::as_u64).ok_or("tab_id and part_id are required")?;
                let found = before.part_catalog.iter().find(|c| c.instance_id.is_none() && c.tab_id == tab && c.part.part_id as u64 == part);
                let found = found.ok_or_else(|| {
                    let have: Vec<String> = before.part_catalog.iter().filter(|c| c.instance_id.is_none()).map(|c| format!("tab {} part {} ({})", c.tab_id, c.part.part_id, c.part.name)).collect();
                    format!("no part {part} in tab {tab}. Available: {}", have.join(", "))
                })?;
                let n = 1 + before.assembly_instances.iter().filter(|i| i.source_tab_id == tab && i.source_part_id as u64 == part).count();
                AssemblyInstance {
                    instance_id: 0,
                    name: format!("{} <{n}>", found.part.name),
                    source_tab_id: tab,
                    source_part_id: found.part.part_id,
                    translation_mm: [0.0; 3],
                    rotation_deg: [0.0; 3],
                    visible: true,
                    external_doc_path: None,
                    config_overrides: vec![],
                    grounded: false,
                    source_version_tag: None,
                }
            }
        };
        if let Some(p) = vec3_arg(args, "position_mm")? {
            instance.translation_mm = p;
        }
        if let Some(r) = vec3_arg(args, "rotation_deg")? {
            instance.rotation_deg = r;
        }
        if let Some(g) = args.get("grounded").and_then(Value::as_bool) {
            instance.grounded = g;
        }
        let asked = instance.instance_id;
        let after = self.snapshot_of(&ClientRequest::UpsertAssemblyInstance { instance })?;
        let made = after.assembly_instances.iter().find(|i| if asked != 0 { i.instance_id == asked } else { !before.assembly_instances.iter().any(|b| b.instance_id == i.instance_id) });
        Ok(json!({ "instance": made.map(to_json), "changes": changes(&before, &after) }))
    }

    fn add_mate(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let kind: AssemblyMateKind = serde_json::from_value(args.get("kind").cloned().unwrap_or_default()).map_err(|_| "unknown mate kind")?;
        let side = |key: &str| -> Result<_, String> {
            let s = args.get(key).ok_or_else(|| format!("{key} is required"))?;
            let id = s.get("instance_id").and_then(Value::as_u64).ok_or_else(|| format!("{key}.instance_id is required"))?;
            let inst = before.assembly_instances.iter().find(|i| i.instance_id == id).ok_or_else(|| format!("there is no instance {id}"))?;
            let part = instance_part(&before, inst).ok_or_else(|| format!("the part of instance {id} is missing"))?;
            let at = s.get("at").and_then(Value::as_str).ok_or_else(|| format!("{key}.at is required"))?;
            let wrong = || format!("{key}.at {at:?}: no such face or circular edge on part {} (instance {id})", part.part_id);
            let (frame, anchor) = match parse_ref(at)? {
                GeomRef::Face { part: p, face } if p == part.part_id => {
                    let (f, _) = face_frame_and_signature(part, face).ok_or_else(wrong)?;
                    (f, infer_mate_anchor(part, &f, Some(face)))
                }
                GeomRef::Edge { part: p, edge, local } if p == part.part_id => {
                    let (f, _) = circular_edge_frame_and_signature(part, edge, local).ok_or_else(wrong)?;
                    (f, circular_edge_anchor(part, edge, local, f))
                }
                _ => return Err(wrong()),
            };
            // `facing` speaks of the way the part looks there; a round edge's own axis is arbitrary.
            let reversed = match parse_ref(at)? {
                GeomRef::Edge { part: p, edge, local } => geometry::find_edge(std::slice::from_ref(part), p, edge, local)
                    .ok()
                    .and_then(|e| geometry::rim_outward(part, e))
                    .is_some_and(|out| out.dot(DVec3::from_array(frame.z_axis_local)) < 0.0),
                GeomRef::Face { .. } => false,
            };
            Ok((id, frame, anchor, reversed))
        };
        let ((instance_a, connector_a, anchor_a, rev_a), (instance_b, connector_b, anchor_b, rev_b)) = (side("a")?, side("b")?);
        if instance_a == instance_b {
            return Err("a and b must be two different instances".into());
        }
        let number = |k: &str| args.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let mate = AssemblyMateSpec {
            id: before.assembly_mates.iter().map(|m| m.id).max().unwrap_or(0) + 1,
            name: str_arg(args, "name")?.map_or_else(|| format!("{kind:?} {}", before.assembly_mates.len() + 1), str::to_string),
            kind,
            instance_a,
            connector_a,
            instance_b,
            connector_b,
            offset_mm: number("offset_mm"),
            angle_deg: number("angle_deg"),
            flipped: args.get("facing").and_then(Value::as_bool).unwrap_or(true) ^ rev_a ^ rev_b,
            anchor_a,
            anchor_b,
            status: None,
        };
        let after = self.snapshot_of(&ClientRequest::UpsertAssemblyMate { mate })?;
        let made = after.assembly_mates.iter().find(|m| !before.assembly_mates.iter().any(|b| b.id == m.id));
        Ok(json!({ "mate": made.map(mate_summary), "changes": changes(&before, &after) }))
    }

    fn export_step(&mut self, args: &Value) -> ToolResult {
        let Some(dir) = self.cfg.export_dir.clone() else {
            return Err("Exports are disabled: the operator must start inventia-mcp with --export-dir <dir>".into());
        };
        let name = str_arg(args, "file_name")?.ok_or("file_name is required")?;
        check_export_name(name)?;
        if self.current()?.is_assembly {
            return Err("the active tab is an Assembly; STEP export works on a Part Studio: select one with get_snapshot(tab_id) first".into());
        }
        let path = export_path(&dir, name)?;
        let frames = self.node_call(&ClientRequest::ExportStep { path: path.to_string_lossy().into_owned() })?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        frames
            .iter()
            .find_map(|f| match f {
                ServerResponse::StepExported { path, bytes_written } => Some(json!({ "path": path, "bytes_written": bytes_written })),
                _ => None,
            })
            .ok_or_else(|| "the node did not export anything".to_string())
    }
}

/// Picture size of `view`, pixels.
const PICTURE_SIZE: (usize, usize) = (960, 720);

/// The part an instance shows: its own evaluated entry first (configurations, linked documents).
fn instance_part<'a>(snap: &'a DocumentSnapshot, i: &AssemblyInstance) -> Option<&'a PartBody> {
    let own = snap.part_catalog.iter().find(|c| c.instance_id == Some(i.instance_id));
    own.or_else(|| snap.part_catalog.iter().find(|c| c.instance_id.is_none() && c.tab_id == i.source_tab_id && c.part.part_id == i.source_part_id))
        .map(|c| &c.part)
}

/// "Sketch 3": the first free name of that form.
fn free_name(snap: &DocumentSnapshot, kind: &str) -> String {
    (1..).map(|n| format!("{kind} {n}")).find(|n| !snap.features.iter().any(|f| f.name() == *n)).unwrap_or_default()
}

/// A plane argument: datum name, flat face reference, `Plane` feature id, or `SketchPlaneRef` JSON.
fn plane_arg(snap: &DocumentSnapshot, v: &Value) -> Result<SketchPlaneRef, String> {
    let by_id = |id: u64| {
        snap.features
            .iter()
            .find_map(|f| match f {
                FeatureNode::Plane(p) if p.id == id => Some(SketchPlaneRef::CustomPlane { plane_id: id, frame: p.frame }),
                _ => None,
            })
            .ok_or_else(|| format!("there is no Plane feature with id {id}"))
    };
    match v {
        Value::Number(n) => by_id(n.as_u64().ok_or("a plane id is a whole number")?),
        Value::String(s) if matches!(s.as_str(), "Top" | "Front" | "Right") => serde_json::from_value(json!({ "Datum": s })).map_err(|e| e.to_string()),
        Value::String(s) if s.contains('/') => match parse_ref(s)? {
            GeomRef::Face { part, face } => geometry::face_plane(&snap.parts, part, face),
            GeomRef::Edge { .. } => Err(format!("{s:?} is an edge; a plane needs a flat face")),
        },
        Value::String(s) => by_id(s.parse().map_err(|_| format!("{s:?} is not a plane: {PLANE_HELP}"))?),
        other => serde_json::from_value(other.clone()).map_err(|e| format!("not a plane ({e}): {PLANE_HELP}")),
    }
}

/// Turn the short form of a feature (references as strings, left-out fields) into the full
/// `FeatureNode`. An existing id starts from that feature, so only changed fields are needed.
fn complete_feature(snap: &DocumentSnapshot, raw: &Map<String, Value>) -> Result<FeatureNode, String> {
    let (kind, given) = match raw.iter().collect::<Vec<_>>().as_slice() {
        [(k, Value::Object(o))] => (k.as_str(), o),
        _ => return Err("feature must have exactly one key, the kind, e.g. {\"Extrude\": {...}}".into()),
    };
    let id = given.get("id").and_then(Value::as_u64).unwrap_or(0);
    let mut full = if id != 0 {
        let old = snap.features.iter().find(|f| f.id() == id).ok_or_else(|| format!("there is no feature {id} in this tab"))?;
        match to_json(old).get(kind) {
            Some(Value::Object(o)) => o.clone(),
            _ => return Err(format!("feature {id} is not a {kind}")),
        }
    } else {
        let d = match kind {
            "Extrude" => json!({ "selected_regions": [], "symmetric": false, "mode": "New", "target_parts": [] }),
            "Revolve" => json!({ "selected_regions": [], "symmetric": false, "mode": "New", "target_parts": [], "angle_deg": 360.0 }),
            "Sweep" => json!({ "selected_regions": [], "mode": "New" }),
            "Chamfer" => json!({ "mode": "EqualDistance", "dist2_mm": given.get("dist1_mm"), "flip_direction": false }),
            "Mirror" => json!({ "merge": false }),
            "Boolean" => json!({ "keep_tools": false }),
            "Plane" => json!({ "offset_mm": 0.0, "tilt_u_deg": 0.0, "tilt_v_deg": 0.0, "visible": true, "frame": inventia_math::PlaneFrame3::default() }),
            "Fillet" => json!({}),
            "Sketch" => json!({ "segments": [], "constraints": [], "closed_loops": [], "regions": [], "visible": true }),
            other => return Err(format!("{other:?} is not a feature kind this tool makes (Extrude, Revolve, Sweep, Fillet, Chamfer, Mirror, Boolean, Plane, Sketch); it must be a FeatureNode name")),
        };
        let mut d = d.as_object().cloned().unwrap_or_default();
        d.insert("name".into(), json!(free_name(snap, kind)));
        d
    };
    for (k, v) in given {
        let list = |f: &dyn Fn(&Value) -> ToolResult| -> ToolResult { v.as_array().ok_or_else(|| format!("{k} must be a list"))?.iter().map(f).collect() };
        let value = match k.as_str() {
            "plane" | "base" | "mirror_plane" => to_json(&plane_arg(snap, v)?),
            "edges" | "path_edges" => list(&|e| match e.as_str().map(parse_ref).transpose()? {
                Some(GeomRef::Edge { part, edge, local }) => geometry::edge_ref(&snap.parts, part, edge, local).map(|r| to_json(&r)),
                Some(_) => Err(format!("{e} is a face, {k} takes edges (\"part/edge/n\")")),
                None => Ok(e.clone()),
            })?,
            "selected_faces" => list(&|e| match e.as_str().map(parse_ref).transpose()? {
                Some(GeomRef::Face { part, face }) => geometry::face_ref(&snap.parts, part, face).map(|r| to_json(&r)),
                Some(_) => Err(format!("{e} is an edge, {k} takes faces (\"part/face\")")),
                None => Ok(e.clone()),
            })?,
            "selected_regions" => {
                let sketch = given.get("sketch_id").or(given.get("profile_sketch_id")).or(full.get("sketch_id")).or(full.get("profile_sketch_id")).cloned();
                list(&|e| Ok(if e.is_u64() { json!({ "sketch_id": sketch, "region_index": e }) } else { e.clone() }))?
            }
            _ => v.clone(),
        };
        full.insert(k.clone(), value);
        // A plain number replaces the formula that would override it.
        if let Some(stem) = k.strip_suffix("_mm")
            && full.contains_key(&format!("{stem}_expr"))
            && !given.contains_key(&format!("{stem}_expr"))
        {
            full.insert(format!("{stem}_expr"), Value::Null);
        }
    }
    full.insert("id".into(), json!(id));
    // Named parts mean "only these"; the feature itself looks at them only without merge_all.
    if given.get("target_parts").and_then(Value::as_array).is_some_and(|t| !t.is_empty()) && !given.contains_key("merge_all") && matches!(kind, "Extrude" | "Revolve" | "Sweep") {
        full.insert("merge_all".into(), json!(false));
    }
    // A formula gives the first value too.
    for (expr, value) in [("depth_expr", "depth_mm"), ("offset_expr", "offset_mm")] {
        if let Some(t) = given.get(expr).and_then(Value::as_str)
            && !given.contains_key(value)
        {
            let vars: Vec<(String, f64)> = snap.variables.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
            full.insert(value.into(), json!(inventia_math::eval_cad_expression(t, &vars, false).map_err(|e| format!("{expr} {t:?}: {e}"))?));
        }
    }
    let mut f: FeatureNode = serde_json::from_value(json!({ kind: full })).map_err(|e| {
        let given: Vec<&str> = given.keys().map(String::as_str).collect();
        format!("{kind} is not a valid FeatureNode: {e} (given: {})", given.join(", "))
    })?;
    let known = to_json(&f);
    if let Some(o) = known.get(kind).and_then(Value::as_object)
        && let Some(k) = given.keys().find(|k| !o.contains_key(*k))
    {
        let fields: Vec<&str> = o.keys().map(String::as_str).collect();
        return Err(format!("{kind}: unknown field {k:?}; it takes {}", fields.join(", ")));
    }
    let part_known = |id: &u32| snap.parts.iter().any(|p| p.part_id == *id);
    let used: Vec<u32> = match &f {
        FeatureNode::Boolean(b) => b.targets.iter().chain(&b.tools).copied().collect(),
        FeatureNode::Mirror(m) => m.target_parts.clone(),
        FeatureNode::Extrude(e) if !e.merge_all => e.target_parts.clone(),
        _ => vec![],
    };
    if id == 0 && let Some(p) = used.iter().find(|p| !part_known(p)) {
        let have: Vec<String> = snap.parts.iter().map(|p| format!("{} ({})", p.part_id, p.name)).collect();
        return Err(format!("there is no part {p}; the parts are {}", have.join(", ")));
    }
    if let FeatureNode::Plane(p) = &mut f {
        p.recompute_frame();
    }
    Ok(f)
}

/// What an edit did, in words an agent can act on.
fn changes(before: &DocumentSnapshot, after: &DocumentSnapshot) -> Value {
    let mut parts = Vec::new();
    for p in &after.parts {
        match before.parts.iter().find(|b| b.part_id == p.part_id) {
            None => parts.push(json!({ "added": part_summary(p) })),
            Some(b) if b.mesh != p.mesh => {
                let (v0, v1) = (b.mass_props.volume_mm3, p.mass_props.volume_mm3);
                parts.push(json!({ "changed": part_summary(p), "volume_change_mm3": geometry::r(v1 - v0) }));
            }
            Some(_) => {}
        }
    }
    for b in &before.parts {
        if !after.parts.iter().any(|p| p.part_id == b.part_id) {
            parts.push(json!({ "removed": { "part_id": b.part_id, "name": b.name } }));
        }
    }
    let ids = |s: &DocumentSnapshot| s.features.iter().map(FeatureNode::id).collect::<Vec<_>>();
    let (old, new) = (ids(before), ids(after));
    let gone: Vec<_> = old.iter().filter(|i| !new.contains(i)).collect();
    let moved: Vec<Value> = after
        .assembly_instances
        .iter()
        .filter(|i| before.assembly_instances.iter().find(|b| b.instance_id == i.instance_id) != Some(i))
        .map(|i| json!({ "instance_id": i.instance_id, "name": i.name, "position_mm": i.translation_mm.map(geometry::r), "rotation_deg": geometry::tidy_rotation(i.rotation_deg) }))
        .collect();
    let mates: Vec<Value> = after.assembly_mates.iter().filter(|m| m.status.is_some()).map(mate_summary).collect();
    let sketches: Vec<String> = after.features.iter().filter_map(|f| if let FeatureNode::Sketch(s) = f { sketch::unmet(s) } else { None }).collect();
    let ok = after.last_error.is_none() && sketches.is_empty() && !(after.is_assembly && !mates.is_empty());
    let mut o = json!({ "parts": parts, "part_count": after.parts.len(), "ok": ok });
    if !gone.is_empty() {
        o["deleted_features"] = json!(gone);
    }
    if after.is_assembly {
        o["moved_instances"] = json!(moved);
        o["mate_problems"] = json!(mates);
    }
    let errors: Vec<String> = after.last_error.iter().cloned().chain(sketches).collect();
    if !errors.is_empty() {
        o["error"] = json!(errors.join("; "));
        o["hint"] = json!("The model has a failing feature. Fix it with upsert_feature, or take the last change back with undo.");
    } else if !ok {
        o["error"] = json!("Some mates cannot hold together: see mate_problems.");
        o["hint"] = json!("Delete or change one of the conflicting mates, or take the last change back with undo.");
    }
    let warnings = warnings(before, after);
    if ok && !warnings.is_empty() {
        o["warning"] = json!(warnings.join(" "));
    }
    o
}

/// Results that built without an error but are probably not what was meant.
fn warnings(before: &DocumentSnapshot, after: &DocumentSnapshot) -> Vec<String> {
    let mut out = Vec::new();
    // Ignores formulas: replacing a number by a formula of the same value changes nothing.
    let shape = |f: &FeatureNode| {
        let mut f = f.clone();
        if let FeatureNode::Extrude(e) = &mut f {
            (e.depth_expr, e.offset_expr) = (None, None);
        }
        f
    };
    let touched: Vec<&FeatureNode> = after
        .features
        .iter()
        .filter(|f| !matches!(f, FeatureNode::Sketch(_) | FeatureNode::Plane(_)))
        .filter(|f| before.features.iter().find(|b| b.id() == f.id()).map(shape) != Some(shape(f)))
        .collect();
    let same = |p: &PartBody| before.parts.iter().any(|b| b.part_id == p.part_id && (b.mass_props.volume_mm3 - p.mass_props.volume_mm3).abs() < 1e-6 && (b.mass_props.surface_area_mm2 - p.mass_props.surface_area_mm2).abs() < 1e-6);
    if !touched.is_empty() && after.parts.len() == before.parts.len() && after.parts.iter().all(same) {
        out.push("The feature was saved, but no part changed. Check its direction, depth, regions and target parts.".to_string());
    }
    let is_new = |f: &FeatureNode| !before.features.iter().any(|b| b.id() == f.id());
    let (n0, n1) = (before.parts.len(), after.parts.len());
    // Whether this edit is meant to change how many parts there are.
    let expected = before.features.iter().any(|b| !after.features.iter().any(|f| f.id() == b.id()))
        || touched.iter().any(|f| match f {
            FeatureNode::Extrude(e) => e.mode == ExtrudeMode::New,
            FeatureNode::Revolve(r) => r.mode == ExtrudeMode::New,
            FeatureNode::Sweep(s) => s.mode == ExtrudeMode::New,
            FeatureNode::Mirror(_) | FeatureNode::Boolean(_) => true,
            _ => false,
        });
    let adds = touched.iter().any(|f| is_new(f) && matches!(f, FeatureNode::Extrude(e) if e.mode == ExtrudeMode::Add));
    if n1 > n0 && n0 > 0 && adds {
        out.push("The added shape touches no part, so it became a part of its own.".to_string());
    } else if n0 > 0 && n1 != n0 && !expected && before.active_tab_id == after.active_tab_id && !after.is_assembly {
        out.push(format!("The number of parts changed from {n0} to {n1}: a body fell apart or pieces no longer touch. Part ids and names may now belong to other pieces; check with view and get_snapshot, or undo."));
    }
    out
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

/// A plain `.step` / `.stp` file name: no folders, no leading dot, printable ASCII only.
fn check_export_name(name: &str) -> Result<(), String> {
    let lower = name.to_ascii_lowercase();
    let ok = !name.is_empty()
        && name.len() <= MAX_EXPORT_NAME
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        && !name.contains("..")
        && (lower.ends_with(".step") || lower.ends_with(".stp"));
    if ok { Ok(()) } else { Err(format!("{name:?} is not a plain .step / .stp file name (letters, digits, '.', '-', '_', space)")) }
}

/// `dir/name` with `dir` created and made absolute (the node may run in another folder).
fn export_path(dir: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create the export folder {}: {e}", dir.display()))?;
    let dir = std::path::absolute(dir).map_err(|e| format!("export folder {}: {e}", dir.display()))?;
    Ok(dir.join(name))
}

fn first_error(frames: &[ServerResponse]) -> Option<String> {
    frames.iter().find_map(|f| match f {
        ServerResponse::Error { message } | ServerResponse::Cloud(CloudResponse::Error { message }) => Some(message.clone()),
        _ => None,
    })
}

fn last_snapshot(frames: &[ServerResponse]) -> Option<&DocumentSnapshot> {
    frames.iter().rev().find_map(|f| match f {
        ServerResponse::Snapshot(s) => Some(s.as_ref()),
        _ => None,
    })
}

fn permission_names(p: Permissions) -> Vec<&'static str> {
    [
        (Permissions::VIEW, "view"),
        (Permissions::COMMENT, "comment"),
        (Permissions::COPY, "copy"),
        (Permissions::EXPORT, "export"),
        (Permissions::LINK, "link"),
        (Permissions::EDIT, "edit"),
        (Permissions::SHARE, "share"),
        (Permissions::MANAGE, "manage"),
    ]
    .into_iter()
    .filter(|(bit, _)| p.contains(*bit))
    .map(|(_, n)| n)
    .collect()
}

fn document_summary(d: &DocumentInfo) -> Value {
    json!({
        "doc_id": d.doc_id,
        "name": d.name,
        "description": d.description,
        "default_branch": d.default_branch,
        "my_permissions": permission_names(d.my_permissions),
        "latest_version": d.latest_version,
        "tab_count": d.tab_count,
    })
}

fn vec3_arg(args: &Value, key: &str) -> Result<Option<[f64; 3]>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => serde_json::from_value(v.clone()).map(Some).map_err(|_| format!("{key} must be [x, y, z]")),
    }
}

fn id_list(args: &Value, key: &str) -> Result<Vec<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(v) => serde_json::from_value(v.clone()).map_err(|_| format!("{key} must be a list of ids")),
    }
}

fn part_summary(p: &PartBody) -> Value {
    let mass = p.material.as_ref().map(|m| geometry::r(p.mass_props.volume_mm3 * m.density_g_cm3 / 1000.0));
    json!({
        "part_id": p.part_id,
        "name": p.name,
        "visible": p.visible,
        "bounds": geometry::bounds(p),
        "volume_mm3": geometry::r(p.mass_props.volume_mm3),
        "surface_area_mm2": geometry::r(p.mass_props.surface_area_mm2),
        "center_of_mass_mm": p.mass_props.center_of_mass_mm.map(geometry::r),
        "material": p.material.as_ref().map(|m| &m.name),
        "mass_g": mass,
    })
}

/// A feature's JSON; a sketch's regions without their outlines, plus its plane's axes.
fn feature_summary(f: &FeatureNode) -> Value {
    let mut v = to_json(f);
    if let FeatureNode::Sketch(s) = f {
        let frame = s.plane.frame();
        v["Sketch"]["regions"] = s
            .regions
            .iter()
            .map(|g| json!({ "index": g.index, "area_mm2": geometry::r(g.area_mm2), "center": [geometry::r(g.centroid_uv.x), geometry::r(g.centroid_uv.y)], "holes": g.holes_ccw.len() }))
            .collect();
        v["Sketch"]["frame"] = json!({ "origin_mm": geometry::r3(frame.origin), "x_axis": geometry::r3(frame.u_axis), "y_axis": geometry::r3(frame.v_axis), "normal": geometry::r3(frame.normal) });
        if let Some(o) = v["Sketch"].as_object_mut() {
            o.remove("closed_loops");
            o.remove("segments");
        }
    }
    v
}

fn mate_summary(m: &AssemblyMateSpec) -> Value {
    json!({
        "mate_id": m.id, "name": m.name, "kind": m.kind, "instance_a": m.instance_a, "instance_b": m.instance_b,
        "offset_mm": m.offset_mm, "angle_deg": m.angle_deg, "facing": m.flipped, "problem": m.status,
    })
}

/// What an agent needs from a snapshot: everything but meshes and view-only runtime data.
pub fn snapshot_summary(s: &DocumentSnapshot) -> Value {
    let mut o = json!({
        "document": s.document.as_ref().map(document_summary),
        "read_only": s.read_only,
        "active_branch": s.active_branch,
        "active_tab_id": s.active_tab_id,
        "tabs": to_json(&s.tabs),
        "is_assembly": s.is_assembly,
        "features": s.features.iter().map(feature_summary).collect::<Vec<_>>(),
        "parts": s.parts.iter().map(part_summary).collect::<Vec<_>>(),
        "variables": to_json(&s.variables),
        "last_error": s.last_error,
        "rollback_before": s.rollback_before,
        "can_undo": s.can_undo,
        "can_redo": s.can_redo,
        "rebuild_ms": s.rebuild_ms,
    });
    if s.is_assembly {
        o["assembly_instances"] = to_json(&s.assembly_instances);
        o["mates"] = s.assembly_mates.iter().map(mate_summary).collect();
        let catalog = s.part_catalog.iter().filter(|c| c.instance_id.is_none());
        o["insertable_parts"] = catalog.map(|c| json!({ "tab_id": c.tab_id, "tab": c.tab_name, "part_id": c.part.part_id, "name": c.part.name })).collect();
    }
    o
}

/// Serialize to JSON; a value that cannot be represented becomes an error string.
fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or_else(|e| Value::String(format!("<not representable as JSON: {e}>")))
}
