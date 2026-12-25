//! The CAD tools an AI agent works with, used by `inventia-mcp` and by the chat. Reading: `list_documents`, `open_document`, `get_snapshot`, `get_geometry`,
//! `view`, `script_api`. Editing (`--allow-edits`): `create_document`, `create_tab`, `add_sketch`,
//! `upsert_feature`, `delete_items`, `undo`, `redo`, `set_variables`, `set_part`,
//! `insert_part`, `add_mate`, `add_script`, `batch`, `make_drawing`, `simulate`, `versions`. Files (`--export-dir`): `export`.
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
use std::time::{Duration, Instant};

use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind};
use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DVec3, MateFrame};
use inventia_protocol::cloud::{
    CloudRequest, CloudResponse, DocFilter, DocScope, DocumentInfo, LOCAL_REMOTE_ID, OpenTarget, Permissions, is_valid_doc_id, is_valid_object_hash,
};
use inventia_protocol::mate_anchor::{circular_edge_anchor, circular_edge_frame_and_signature, face_frame_and_signature, infer_mate_anchor};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, MaterialRequest, TreeFolder, DEFAULT_SERVER_ADDR, DocumentSnapshot, DrawingExportFormat, ExtrudeMode, FeatureNode, PartBody, PartMaterial, ServerResponse, SheetMetalData, SheetMetalOp,
    SketchPlaneRef, StudioTabKind, SurfaceOp,
};
use serde_json::{Map, Value, json};

mod batch;
mod find;
mod geometry;
mod measure;
mod modelling;
mod node;
mod picture;
mod script;
mod sketch;
mod study;
mod versions;

use geometry::{GeomRef, parse_ref};
use node::{LinkError, NodeLink};

/// What the tools may do. Everything that writes is off unless asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolsConfig {
    /// Node address; loopback only ([`check_loopback`]).
    pub node_addr: String,
    /// Every tool that changes something is refused unless set.
    pub allow_edits: bool,
    /// `add_script` with code is refused unless set (scripts run without a sandbox).
    pub allow_scripts: bool,
    /// `export` is refused unless set; exports are written only inside this folder.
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
pub const TOOL_NAMES: [&str; 27] = [
    "list_documents", "create_document", "open_document", "create_tab", "get_snapshot", "get_geometry", "measure", "check_overlaps", "view", "wait", "batch", "add_sketch",
    "upsert_feature", "delete_items", "undo", "redo", "set_variables", "set_part", "insert_part", "set_folder", "add_mate", "script_api", "add_script", "make_drawing", "simulate", "versions", "export",
];
/// Tools that answer in full with `detail: true`.
const WITH_DETAIL: [&str; 13] = [
    "create_tab", "open_document", "create_document", "get_snapshot", "get_geometry", "add_sketch", "upsert_feature", "delete_items", "undo", "redo", "set_variables", "set_part", "insert_part",
];
/// Faces and edges `get_geometry` lists unless told otherwise (each).
const LISTED: usize = 40;
/// Parts, instances and mates named one by one in what an edit changed.
const PARTS_NAMED: usize = 12;
/// Rows of each list `get_snapshot` gives unless told otherwise.
const ROWS: usize = 40;
/// An instance that moved less (mm, degrees) stayed where it was.
const MOVED: f64 = 1e-3;

/// How long a call waits for the node before it says that it is still computing: programs that
/// use the tools give up on silent ones.
const PATIENCE: Duration = Duration::from_secs(45);
/// The same for tools that do many things in one call.
const LONG_PATIENCE: Duration = Duration::from_secs(200);

/// Longest export file name accepted by `export`.
const MAX_EXPORT_NAME: usize = 128;

const PLANE_HELP: &str = "\"Top\" (XY, up), \"Front\" (XZ, facing -Y) or \"Right\" (YZ, facing +X); a flat face \"part/face\" from get_geometry; or the id of a Plane feature";

/// How `upsert_feature` is used (`tests/stdio_tools.rs` builds parts exactly like this).
const FEATURE_HELP: &str = r##"Create (id 0 or no id) or change (existing id) one feature of the active Part Studio and rebuild. 'feature' has one key, the kind. When changing, give only the fields that change. Left-out fields get sensible defaults; an unknown field is an error.
{"Extrude": {"sketch_id": 5, "depth_mm": 10, "mode": "New"}}: mode New = separate part, Add = join, Remove = cut. selected_regions = region indexes of the sketch; without it the whole profile is taken by the even-odd rule: a shape inside another is a hole. Positive depth goes along the plane's normal, negative goes the other way: to cut INTO a part from a sketch on its face, use a negative depth. symmetric: true = half to each side. offset_mm starts that far from the sketch plane along the normal (e.g. the floor thickness of a hollow box). depth_expr and offset_expr take formulas such as "-#height / 2". Add and Remove work on every part they touch; target_parts: [2] limits them to those parts. selected_faces: ["1/3"] extrudes flat faces instead of a sketch.
{"Revolve": {"sketch_id": 5, "axis": "SketchV", "angle_deg": 360}}: axis SketchU, SketchV (the sketch's own x / y axis), WorldX, WorldY, WorldZ or {"SketchLine": {"sketch_id": 5, "curve_id": 3}}. The profile must lie on one side of the axis. mode, target_parts and selected_regions as for Extrude.
{"Fillet": {"edges": ["1/4/0"], "radius_mm": 2}}, {"Chamfer": {"edges": ["1/4/0"], "dist1_mm": 1}}: edges from get_geometry, or a search: "edges": {"find": {"kind": "edge", "type": "line", "direction": "z", "made_by": 7}}.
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
        let mut properties = properties;
        if WITH_DETAIL.contains(&name) {
            properties["detail"] = json!({ "type": "boolean", "description": "Everything instead of the short answer (long)." });
        }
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
            "at": text("A flat or cylindrical face \"part/face\", or a circular edge \"part/edge/n\" (a hole's rim), from get_geometry."),
            "point_mm": vec3("For a Ball mate instead of 'at': a point in the part's own coordinates, such as the centre of a sphere.")
        },
        "required": ["instance_id"],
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
            "The active tab (or tab_id, which becomes active): tabs, features in order (one line each), parts with size, variables, assembly instances and mates, drawing or study results, and the rebuild error if a feature failed. Long lists are cut, 'more' says so: use search, or offset and limit. feature_ids gives those features in full (the JSON upsert_feature takes).".into(),
            json!({
                "tab_id": { "type": "integer", "minimum": 0, "description": "Tab to switch to first (ids from 'tabs')." }, "feature_ids": ids("Features to show in full."),
                "search": text("Only features, parts, instances, mates and insertable parts whose line has this text (capitals do not matter)."),
                "offset": { "type": "integer", "minimum": 0, "description": "Skip this many of each list." },
                "limit": { "type": "integer", "minimum": 1, "description": "Most rows of each list (40)." },
            }),
            &[],
            true,
        ),
        tool(
            "get_geometry",
            "Find faces and edges",
            format!("Faces and edges with their size, direction and place, and the reference strings other tools take (\"part/face\", \"part/edge/n\"). Say what you look for: all the fields filter, and without limit the {LISTED} largest of each are listed. References can change when the model does. In an Assembly, coordinates are the part's own. {}", find::FIND_HELP),
            find::schema(),
            &[],
            true,
        ),
        tool(
            "measure",
            "Measure",
            "Distance and angle between a and b: two bodies (the smallest distance and where, or how much they overlap), or faces, edges and points (distance between parallel planes or axes, between centres, and the angle). Only a: its size, radius and direction.".into(),
            json!({ "a": { "description": "A face or edge reference, a point [x, y, z], {\"part_id\": 1}; in an Assembly {\"instance_id\": 1} or {\"instance_id\": 1, \"at\": \"part/face\"}." }, "b": { "description": "The same (leave out to measure only a)." } }),
            &["a"],
            true,
        ),
        tool(
            "check_overlaps",
            "Check for overlaps",
            "Which bodies of the active tab go into each other, how much and where: parts of a Part Studio or instances of an Assembly. Parts that only touch do not count. Do it before you call a design finished.".into(),
            json!({ "ids": ids("Only these parts / instances (default: all visible)."), "clearance_mm": number("Also list bodies closer than this without overlapping."), "min_depth_mm": number("Count only what goes deeper into each other than this (default 0.01). Raise it when press fits are meant."), "limit": { "type": "integer", "description": "Pairs listed, the deepest first (default 20)." } }),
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
            "wait",
            "Wait or stop",
            "Only after another tool answered that it is still computing: wait for its result, or stop it. Answers with what the tool changed.".into(),
            json!({ "cancel": { "type": "boolean", "description": "Stop it instead; a stopped edit changes nothing." } }),
            &[],
            true,
        ),
        tool(
            "batch",
            "Many edits at once",
            format!("{} Tools: {}.{edits}", batch::HELP, batch::STEPS.join(", ")),
            json!({
                "steps": { "type": "array", "minItems": 1, "items": { "type": "object", "properties": {
                    "tool": { "type": "string", "enum": batch::STEPS },
                    "args": { "type": "object", "description": "The arguments of that tool." },
                    "as": text("Name for later steps, without $.")
                }, "required": ["tool", "args"], "additionalProperties": false } },
                "keep_on_error": { "type": "boolean", "description": "Keep the steps before a failing one (default false)." }
            }),
            &["steps"],
            false,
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
            format!("{FEATURE_HELP}{}{edits}", modelling::HELP),
            json!({ "feature": { "type": "object", "description": "One feature, e.g. {\"Extrude\": {...}}." } }),
            &["feature"],
            false,
        ),
        tool(
            "delete_items",
            "Delete",
            format!("Delete features (with everything built on them), variables nothing uses, assembly instances (one of a subassembly takes all of it along), mates or folders of the active tab, in one undo step.{edits}"),
            json!({ "feature_ids": ids("Feature ids."), "instance_ids": ids("Assembly instance ids."), "mate_ids": ids("Mate ids."), "folder_ids": ids("Folders; the contents stay, except those of a subassembly."), "variables": { "type": "array", "items": { "type": "string" }, "description": "Variable names." } }),
            &[],
            false,
        ),
        tool("undo", "Undo", format!("Undo the last changes of the active tab, whoever made them.{edits}"), json!({ "steps": { "type": "integer", "minimum": 1, "description": "How many (default 1)." } }), &[], false),
        tool("redo", "Redo", format!("Redo undone changes.{edits}"), json!({ "steps": { "type": "integer", "minimum": 1, "description": "How many (default 1)." } }), &[], false),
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
            format!("Set the name, colour or material of a part, or hide it; colour, material and visible also for several (part_ids). Materials: {}.{edits}", PartMaterial::library().iter().map(|m| m.name.as_str()).collect::<Vec<_>>().join(", ")),
            json!({ "part_id": { "type": "integer" }, "part_ids": ids("Several parts instead of part_id."), "visible": { "type": "boolean" }, "name": text("New name."), "color": text("\"#rrggbb\"."), "material": { "description": "A name from the list, one of the user's own or one already used in the document; or a new one: {\"name\": \"Depron\", \"density_g_cm3\": 0.033}, for simulations also youngs_modulus_mpa, poisson_ratio, yield_strength_mpa, ultimate_strength_mpa." } }),
            &[],
            false,
        ),
        tool(
            "insert_part",
            "Insert part",
            format!("Put a part of a Part Studio into the active Assembly, or move an existing instance (instance_id). The tab_id of another Assembly without a part_id inserts all of it as one body that follows its changes. Ground the first one, then position the others with add_mate.{edits}"),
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
            "set_folder",
            "Folder",
            format!("Group rows of the active tab's tree in a folder, so that people find their way: give a name and features, parts or instances. With folder_id: another name or other contents. delete_items with folder_ids removes a folder and keeps its contents.{edits}"),
            json!({ "folder_id": { "type": "integer", "description": "Folder to change." }, "name": text("Name."), "features": ids("Feature ids."), "parts": ids("Part ids."), "instances": ids("Instance ids.") }),
            &[],
            false,
        ),
        tool(
            "add_mate",
            "Add mate",
            format!("Connect two instances of the active Assembly at a face or hole. Fastened = no movement, Revolute = turns, Slider = slides, Cylindrical = both, Planar = flat faces stay together, Parallel = same direction, Ball = two points stay together and it turns every way. A mate that cannot hold together with the others is refused and nothing changes.{edits}"),
            json!({
                "kind": { "type": "string", "enum": ["Fastened", "Revolute", "Slider", "Cylindrical", "Planar", "Parallel", "Ball"] },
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
            "make_drawing",
            "Make a drawing",
            format!("Make a Drawing tab of the active Assembly, or of a part of the active Part Studio: views in third-angle arrangement at a fitting scale, with the sizes given in the sketches. The active tab stays the same.{edits}"),
            json!({
                "name": text("Tab name."),
                "part_id": { "type": "integer", "description": "Part to draw (Part Studio with several parts)." },
                "views": { "type": "array", "items": { "type": "string", "enum": ["Front", "Top", "Right", "Iso"] }, "description": "Default: all four." },
                "sheet": { "type": "string", "enum": ["A4", "A3", "A2", "A1", "A0"], "description": "Default A3." },
                "portrait": { "type": "boolean" },
                "scale": number("Paper size / real size, e.g. 0.5 for 1:2 (default: the largest usual scale that fits)."),
                "notes": { "type": "array", "items": { "type": "string" }, "description": "Texts for the lower left corner." }
            }),
            &[],
            false,
        ),
        tool(
            "simulate",
            "Stress study",
            format!("How the model of the active tab bends and where it may break: linear static finite elements. Answers with stress, displacement and safety factor per body; the study stays in its own tab and the active tab stays the same. In an Assembly, touching parts are bonded and faces are written {{\"instance_id\": 1, \"at\": \"part/face\"}}.{edits}"),
            json!({
                "fixed": { "type": "array", "description": "Faces that are held." },
                "loads": { "type": "array", "minItems": 1, "items": { "type": "object" }, "description": "{\"faces\": [...], \"force_n\": [0, 0, -100]} (total force), {\"faces\": [...], \"pressure_mpa\": 1} or {\"gravity\": true}." },
                "bodies": ids("Only these parts / instances (default: all visible)."),
                "material": text("For parts without one."),
                "element_size_mm": number("Smaller = more exact and slower (default: chosen from the size)."),
                "name": text("Tab name.")
            }),
            &["fixed", "loads"],
            false,
        ),
        tool(
            "versions",
            "Versions and branches",
            format!("{}{edits}", versions::HELP),
            json!({
                "action": { "type": "string", "enum": ["list", "create_version", "create_branch", "switch_branch", "merge"] },
                "name": text("Version or branch name."),
                "description": text("For create_version."),
                "prefer": { "type": "string", "enum": ["theirs", "ours"], "description": "For merge." }
            }),
            &["action"],
            false,
        ),
        tool(
            "export",
            "Export a file",
            format!("Save a file; the ending chooses what. .step: the parts of the active Part Studio (part_ids: only these). .dxf with faces: the outline of flat faces, for laser cutting. .pdf or .dxf with tab_id of a Drawing: the sheet.{export}"),
            json!({
                "file_name": text("Plain file name, e.g. \"bracket.step\" (no folders)."),
                "part_ids": ids("For .step."),
                "faces": { "type": "array", "description": "For .dxf: flat faces \"part/face\" of the active Part Studio." },
                "tab_id": { "type": "integer", "description": "Drawing tab, for .pdf and .dxf." }
            }),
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
    /// The current call asked for full answers.
    detail: bool,
    /// The state before a call the node has not finished, and the tool's name.
    unfinished: Option<(String, Option<DocumentSnapshot>)>,
    /// Inside `batch`: `last` is current, and undo steps are joined at the end.
    in_batch: bool,
    /// The current call gives up waiting then.
    deadline: Instant,
    /// What people who follow the agent were last shown: tab and picture.
    shown: Option<(u64, Look)>,
    /// Direction, middle and radius of the picture the current call made.
    looked: Option<Look>,
}

/// Direction towards the viewer, middle and radius (mm).
type Look = (DVec3, DVec3, f64);

impl Tools {
    pub fn new(cfg: ToolsConfig) -> Self {
        Self { cfg, link: None, open_doc: None, target: None, read_only: false, last: None, detail: false, unfinished: None, in_batch: false, deadline: Instant::now(), shown: None, looked: None }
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
        self.deadline = Instant::now() + PATIENCE;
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
        self.in_batch = false;
        TOOL_NAMES.contains(&name).then(|| {
            let patience = if matches!(name, "batch" | "simulate" | "make_drawing" | "check_overlaps") { LONG_PATIENCE } else { PATIENCE };
            self.deadline = Instant::now() + patience;
            if name != "wait" {
                self.catch_up()?;
            }
            let before = self.last.clone();
            let since = Instant::now();
            self.looked = None;
            let out = self.run(name, args.clone());
            self.show_followers();
            let (what, bytes) = match &out {
                Ok(o) => ("ok", o.json.to_string().len()),
                Err(e) => ("error", e.len()),
            };
            log::info!("Tool {name}: {what}, {} ms, {bytes} bytes", since.elapsed().as_millis());
            if let Err(e) = &out {
                log::info!("Tool {name} answered: {}", e.chars().take(300).collect::<String>());
            }
            if self.link.as_ref().is_some_and(NodeLink::is_owed) && self.unfinished.is_none() {
                self.unfinished = Some((name.to_string(), before));
            }
            out
        })
    }

    /// Lets those who follow the agent see the tab it works in: from where it last looked, or
    /// the whole tab after it changed or was opened.
    fn show_followers(&mut self) {
        let Some(snap) = &self.last else { return };
        let Some(link) = self.link.as_mut().filter(|l| !l.is_owed()) else { return };
        let tab = snap.active_tab_id;
        let whole = || {
            let b = snap.scene.bounds.filter(|b| b.is_valid())?;
            let (lo, hi) = (b.min.as_dvec3(), b.max.as_dvec3());
            let dir = self.shown.filter(|s| s.0 == tab).map_or_else(|| picture::direction("iso").map(|d| d.0), |s| Some(s.1.0))?;
            Some((dir, (lo + hi) / 2.0, (hi - lo).length() / 2.0))
        };
        let Some(look) = self.looked.or_else(whole) else { return };
        if self.shown == Some((tab, look)) {
            return;
        }
        let (dir, mid, radius) = look;
        let away = (radius * 3.2).max(1.0);
        let up = if dir.normalize().z.abs() > 0.99 { DVec3::Y } else { DVec3::Z };
        let view = ClientRequest::SendViewportState {
            tab_id: tab,
            eye_mm: (mid + dir.normalize() * away).to_array(),
            target_mm: mid.to_array(),
            up: up.to_array(),
            ortho_scale: away,
            is_ortho: false,
            cursor_world_mm: None,
        };
        if link.tell(&view).is_ok() {
            self.shown = Some((tab, look));
        }
    }

    /// Takes in the result of a call that was given up on.
    fn catch_up(&mut self) -> Result<(), String> {
        let Some((tool, before)) = self.unfinished.take() else { return Ok(()) };
        let Some(link) = self.link.as_mut() else { return Ok(()) };
        link.deadline = self.deadline;
        match link.late_answers() {
            Ok(frames) => {
                if let Some(s) = last_snapshot(&frames) {
                    self.last = Some(s.clone());
                }
                match first_error(&frames) {
                    Some(e) => Err(format!("{tool}, which was still computing, did not work: {e}. This call was not run")),
                    None => Ok(()),
                }
            }
            Err(LinkError::Busy(m)) => {
                self.unfinished = Some((tool, before));
                Err(format!("{m}. This call was not run"))
            }
            Err(LinkError::Broken(m)) => {
                self.forget_link();
                Err(m)
            }
        }
    }

    fn wait(&mut self, args: &Value) -> ToolResult {
        self.connect()?;
        if args.get("cancel").and_then(Value::as_bool).unwrap_or(false)
            && let Some(link) = self.link.as_mut()
        {
            link.cancel()?;
        }
        let unfinished = self.unfinished.clone();
        self.catch_up().map_err(|e| e.trim_end_matches(". This call was not run").to_string())?;
        if self.open_doc.is_none() {
            return Ok(json!({ "done": "nothing is being computed" }));
        }
        let after = self.current()?;
        Ok(match unfinished {
            Some((tool, Some(before))) if before.active_tab_id == after.active_tab_id => json!({ "done": tool, "changes": self.changed(&before, &after) }),
            Some((tool, _)) => json!({ "done": tool, "snapshot": tab_summary(&after, self.detail, &Rows::default()) }),
            None if args.get("cancel") == Some(&json!(true)) => json!({ "done": "stopped; nothing is being computed now" }),
            None => json!({ "done": "nothing is being computed" }),
        })
    }

    fn forget_link(&mut self) {
        // A broken link loses the node's binding to the open document too.
        self.link = None;
        self.open_doc = None;
        self.unfinished = None;
    }

    fn run(&mut self, name: &str, mut args: Value) -> Result<Output, String> {
        self.detail = args.as_object_mut().and_then(|o| o.remove("detail")).and_then(|d| d.as_bool()).unwrap_or(false);
        // The searches in a batch wait for the steps before them.
        if name != "batch" && find::used_in(&args) {
            let snap = self.current()?;
            find::expand(&snap, &mut args, None)?;
        }
        let args = &args;
        let json = match name {
            "view" => return self.view(args),
            "wait" => self.wait(args),
            "batch" => self.batch(args),
            "list_documents" => self.list_documents(args),
            "create_document" => self.create_document(args),
            "open_document" => self.open_document(args),
            "create_tab" => self.create_tab(args),
            "get_snapshot" => self.get_snapshot(args),
            "get_geometry" => self.get_geometry(args),
            "measure" => self.measure(args),
            "check_overlaps" => self.check_overlaps(args),
            "add_sketch" => self.add_sketch(args),
            "upsert_feature" => self.upsert_feature(args),
            "delete_items" => self.delete_items(args),
            "undo" => self.step_back(args, &ClientRequest::Undo),
            "redo" => self.step_back(args, &ClientRequest::Redo),
            "set_variables" => self.set_variables(args),
            "set_part" => self.set_part(args),
            "insert_part" => self.insert_part(args),
            "set_folder" => self.set_folder(args),
            "add_mate" => self.add_mate(args),
            "script_api" => Ok(json!({ "reference": inventia_script::runtime::SCRIPT_API_MD })),
            "add_script" => self.add_script(args),
            "make_drawing" => self.make_drawing(args),
            "simulate" => self.simulate(args),
            "versions" => self.versions(args),
            "export" => self.export(args),
            other => Err(format!("there is no tool {other:?}")),
        };
        Ok(Output { json: json?, png: None })
    }

    /// Connect to the node when there is no connection yet.
    fn connect(&mut self) -> Result<(), String> {
        if self.link.is_none() {
            self.link = Some(NodeLink::connect(&self.cfg.node_addr)?);
            self.shown = None;
            self.open_doc = None;
            self.read_only = false;
            self.last = None;
        }
        Ok(())
    }

    fn node_call(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, String> {
        self.connect()?;
        let Some(link) = self.link.as_mut() else { return Err("no node connection".into()) };
        link.deadline = self.deadline;
        link.call(req).map_err(|e| {
            if matches!(e, LinkError::Broken(_)) {
                self.forget_link();
            }
            e.into()
        })
    }

    /// `req`'s snapshot (kept as `last`), or the node's error.
    fn snapshot_of(&mut self, req: &ClientRequest) -> Result<DocumentSnapshot, String> {
        let frames = self.node_call(req)?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        // Some edits (moving an instance, a part's looks) are answered with only what changed.
        let frames = if last_snapshot(&frames).is_some() { frames } else { self.node_call(&ClientRequest::GetSnapshot)? };
        let mut snap = last_snapshot(&frames).ok_or_else(|| first_error(&frames).unwrap_or_else(|| "the node sent no snapshot".into()))?.clone();
        // An older state while somebody's edit is computed (or the document opens).
        while snap.computing {
            if Instant::now() > self.deadline {
                return Err(self.link.as_ref().map(NodeLink::busy_message).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_millis(300));
            if let Some(s) = last_snapshot(&self.node_call(&ClientRequest::GetSnapshot)?) {
                snap = s.clone();
            }
        }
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
        match &self.last {
            Some(s) if self.in_batch => Ok(s.clone()),
            _ => self.snapshot_of(&ClientRequest::GetSnapshot),
        }
    }

    /// What an edit did, short or in full.
    fn changed(&self, before: &DocumentSnapshot, after: &DocumentSnapshot) -> Value {
        changes(before, after, self.detail)
    }

    fn step_back(&mut self, args: &Value, req: &ClientRequest) -> ToolResult {
        self.may_edit()?;
        let steps = args.get("steps").map_or(Some(1), Value::as_u64).filter(|n| *n > 0).ok_or("steps must be 1 or more")?;
        let before = self.current()?;
        let redo = matches!(req, ClientRequest::Redo);
        let mut done = 0;
        while done < steps && self.last.as_ref().is_some_and(|s| if redo { s.can_redo } else { s.can_undo }) {
            self.snapshot_of(req)?;
            done += 1;
        }
        if done == 0 {
            return Err(format!("there is nothing to {}", if redo { "redo" } else { "undo" }));
        }
        let after = self.current()?;
        Ok(json!({ "steps": done, "undo_steps_left": after.undo_depth, "changes": self.changed(&before, &after) }))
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
        self.read_only |= last_snapshot(&frames).is_some_and(|s| s.read_only);
        let snapshot = last_snapshot(&frames).map(|s| tab_summary(s, self.detail, &Rows::default()));
        self.last = last_snapshot(&frames).cloned();
        let mut out = json!({
            "document": document_summary(&info),
            "target": target,
            "read_only": self.read_only,
            "snapshot": snapshot,
        });
        if self.last.as_ref().is_some_and(|s| s.computing) {
            match self.snapshot_of(&ClientRequest::GetSnapshot) {
                Ok(s) => out["snapshot"] = tab_summary(&s, self.detail, &Rows::default()),
                Err(e) => out["computing"] = json!(e),
            }
        }
        Ok(out)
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
        Ok(json!({ "tab_id": tab_id, "snapshot": tab_summary(&snap, self.detail, &Rows::default()) }))
    }

    fn get_snapshot(&mut self, args: &Value) -> ToolResult {
        self.need_document()?;
        let req = match args.get("tab_id") {
            None | Some(Value::Null) => ClientRequest::GetSnapshot,
            Some(v) => ClientRequest::SelectTab { tab_id: v.as_u64().ok_or("tab_id must be a non-negative integer")? },
        };
        let snap = self.snapshot_of(&req)?;
        let full = id_list(args, "feature_ids")?;
        if full.is_empty() {
            let whole = |k: &str| args.get(k).filter(|v| !v.is_null()).map(|v| v.as_u64().ok_or(format!("{k} must be a whole number"))).transpose();
            let rows = Rows {
                search: str_arg(args, "search")?.map(str::to_lowercase).filter(|s| !s.trim().is_empty()),
                offset: whole("offset")?.unwrap_or(0) as usize,
                limit: whole("limit")?.map_or(ROWS, |n| n.max(1) as usize),
            };
            return Ok(tab_summary(&snap, self.detail, &rows));
        }
        if let Some(id) = full.iter().find(|id| !snap.features.iter().any(|f| f.id() == **id)) {
            return Err(format!("there is no feature {id} in this tab"));
        }
        Ok(json!({ "features": snap.features.iter().filter(|f| full.contains(&f.id())).map(feature_summary).collect::<Vec<_>>() }))
    }

    fn get_geometry(&mut self, args: &Value) -> ToolResult {
        let snap = self.current()?;
        let hits = find::search(&snap, args, None)?;
        let filtered = args.as_object().is_some_and(|o| o.keys().any(|k| k != "part_ids" && k != "limit"));
        let limit = find::limit(args).unwrap_or(if self.detail || filtered { 200 } else { LISTED });
        let wanted = id_list(args, "part_ids")?;
        let shown: Vec<&PartBody> = find::parts(&snap).into_iter().filter(|p| wanted.is_empty() || wanted.contains(&u64::from(p.part_id))).collect();
        if self.detail {
            let describe = |p: &PartBody| {
                let mine = || hits.iter().filter(|h| h.part.part_id == p.part_id);
                json!({
                    "part_id": p.part_id, "name": p.name, "bounds": geometry::bounds(p), "face_count": p.mesh.faces.len(), "edge_count": p.mesh.edges.len(),
                    "faces": mine().filter_map(|h| if let find::What::Face(f) = h.what { Some(geometry::describe_face(p, f)) } else { None }).take(limit).collect::<Vec<_>>(),
                    "edges": mine().filter_map(|h| if let find::What::Edge(e) = h.what { Some(geometry::describe_edge(p, e)) } else { None }).take(limit).collect::<Vec<_>>(),
                })
            };
            if snap.is_assembly {
                let list = snap.assembly_instances.iter().filter_map(|i| {
                    let p = instance_part(&snap, i).filter(|p| shown.iter().any(|s| s.part_id == p.part_id))?;
                    Some(json!({ "instance_id": i.instance_id, "instance": i.name, "part": describe(p) }))
                });
                return Ok(json!({ "instances": list.collect::<Vec<_>>() }));
            }
            return Ok(json!({ "parts": shown.into_iter().map(describe).collect::<Vec<_>>() }));
        }
        let mut o = json!({});
        let rows = Rows::default();
        if !filtered {
            rows.put(&mut o, "parts", shown.iter().map(|p| {
                let mut b = part_brief(p);
                b["faces"] = json!(p.mesh.faces.len());
                b["edges"] = json!(p.mesh.edges.len());
                b
            }));
        }
        if snap.is_assembly {
            let of = snap.assembly_instances.iter().filter(|i| !filtered || shown.iter().any(|p| p.part_id == i.source_part_id));
            rows.put(&mut o, "instances", of.map(|i| json!({ "instance_id": i.instance_id, "name": i.name, "part_id": i.source_part_id })));
        }
        for (key, face) in [("faces", true), ("edges", false)] {
            let of: Vec<&find::Hit> = hits.iter().filter(|h| matches!(h.what, find::What::Face(_)) == face).collect();
            if !of.is_empty() {
                o[key] = of.iter().take(limit).map(|h| Value::String(h.line())).collect();
            }
            if of.len() > limit {
                o[format!("more_{key}")] = json!(format!("{} of {} listed; filter to see others", limit, of.len()));
            }
        }
        if hits.is_empty() {
            o["found"] = json!("nothing fits");
        }
        Ok(o)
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
                    let (r, t) = measure::placement(i);
                    Some(item(p, Box::new(move |v| r * v + t)))
                })
                .collect()
        } else {
            snap.parts.iter().filter(|p| shown(p)).map(|p| item(p, Box::new(|v| v))).collect()
        };
        let with_sketches = args.get("sketches").and_then(Value::as_bool);
        let used = |id: u64| snap.features.iter().any(|f| f.used_sketches().contains(&id));
        let sketches: Vec<_> = snap
            .features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::Sketch(s) if s.visible && with_sketches.unwrap_or_else(|| !used(s.id)) => Some(s),
                _ => None,
            })
            .collect();
        let pic = picture::draw(&items, &sketches, dir, section, PICTURE_SIZE)?;
        self.looked = Some((dir.0, pic.middle, pic.radius_mm));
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
        let made = self.last.as_ref().and_then(|s| s.features.iter().find(|f| Some(f.id()) == out["feature_id"].as_u64()));
        let Some(FeatureNode::Sketch(made)) = made else { return Ok(out) };
        if !self.detail {
            out["regions"] = json!(regions(made));
            if !matches!(made.plane, SketchPlaneRef::Datum(_)) {
                out["frame"] = frame(made);
            }
        }
        if made.regions.is_empty() {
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
        let mut out = json!({ "feature_id": made.map(FeatureNode::id), "changes": self.changed(before, &after) });
        if self.detail {
            out["feature"] = json!(made.map(feature_summary));
        } else if asked == 0 {
            out["name"] = json!(made.map(FeatureNode::name));
        }
        Ok(out)
    }

    fn delete_items(&mut self, args: &Value) -> ToolResult {
        let (feature_ids, instance_ids, mate_ids) = (id_list(args, "feature_ids")?, id_list(args, "instance_ids")?, id_list(args, "mate_ids")?);
        let folder_ids = id_list(args, "folder_ids")?;
        let gone: Vec<String> = match args.get("variables").filter(|v| !v.is_null()) {
            None => vec![],
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| "variables must be a list of names")?,
        };
        let gone: Vec<&str> = gone.iter().map(|n| n.trim_start_matches('#')).collect();
        let items = [&feature_ids, &instance_ids, &mate_ids, &folder_ids].iter().any(|l| !l.is_empty());
        if !items && gone.is_empty() {
            return Err("give feature_ids, variables, instance_ids, mate_ids or folder_ids".into());
        }
        self.may_edit()?;
        let snap = self.current()?;
        let missing = |ids: &[u64], known: Vec<u64>| ids.iter().find(|id| !known.contains(id)).copied();
        let unknown = missing(&feature_ids, snap.features.iter().map(FeatureNode::id).collect())
            .or(missing(&instance_ids, snap.assembly_instances.iter().map(|i| i.instance_id).collect()))
            .or(missing(&mate_ids, snap.assembly_mates.iter().map(|m| m.id).collect()))
            .or(missing(&folder_ids, snap.folders.iter().map(|f| f.id).collect()));
        if let Some(id) = unknown {
            return Err(format!("nothing with id {id} in this tab; nothing was deleted"));
        }
        let (mut variables, removed): (Vec<_>, Vec<_>) = snap.variables.iter().cloned().partition(|v| !gone.contains(&v.name.as_str()));
        if let Some(n) = gone.iter().find(|n| !removed.iter().any(|v| v.name == **n)) {
            return Err(format!("there is no variable {n:?}; nothing was deleted"));
        }
        let mut after = snap.clone();
        if items {
            after = self.snapshot_of(&ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, folder_ids, connector_ids: vec![] })?;
        }
        if !gone.is_empty() {
            // Looked at after the features are gone: what used the variable may be among them.
            let users = users_of(&gone, &after, &variables);
            if !users.is_empty() {
                self.undo_to(snap.undo_depth)?;
                return Err(format!("still used by {}; nothing was deleted", users.join(", ")));
            }
            inventia_math::evaluate_variables_strict(&mut variables)?;
            after = self.snapshot_of(&ClientRequest::UpsertVariables { variables })?;
            after = self.join_steps(snap.undo_depth, after)?;
        }
        Ok(json!({ "changes": self.changed(&snap, &after) }))
    }

    fn set_variables(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let snap = before.clone();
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
        let after = self.snapshot_of(&ClientRequest::UpsertVariables { variables })?;
        Ok(json!({ "variables": variable_lines(&after), "changes": self.changed(&before, &after) }))
    }

    fn set_part(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let mut ids = id_list(args, "part_ids")?;
        ids.extend(args.get("part_id").filter(|v| !v.is_null()).map(|v| v.as_u64().ok_or("part_id must be a part's id")).transpose()?);
        if ids.is_empty() {
            return Err("part_id is required".into());
        }
        if let Some(id) = ids.iter().find(|id| !before.parts.iter().any(|p| u64::from(p.part_id) == **id)) {
            return Err(format!("there is no part {id} in this tab"));
        }
        let part_ids: Vec<u32> = ids.iter().map(|id| *id as u32).collect();
        let mut requests = Vec::new();
        if let Some(name) = str_arg(args, "name")? {
            let [part_id] = part_ids[..] else { return Err("name goes to one part at a time".into()) };
            requests.push(ClientRequest::RenamePart { part_id, name: name.to_string() });
        }
        if let Some(c) = str_arg(args, "color")? {
            let hex = c.strip_prefix('#').filter(|h| h.len() == 6).and_then(|h| u32::from_str_radix(h, 16).ok()).ok_or("color must be \"#rrggbb\"")?;
            let ch = |shift: u32| ((hex >> shift) & 255) as f32 / 255.0;
            requests.push(ClientRequest::SetPartColor { part_ids: part_ids.clone(), color_rgba: [ch(16), ch(8), ch(0), 1.0] });
        }
        if let Some(m) = args.get("material").filter(|v| !v.is_null()) {
            let material = self.material(&before, m)?;
            requests.push(ClientRequest::SetPartMaterial { part_ids: part_ids.clone(), material: Some(material) });
        }
        if let Some(visible) = args.get("visible").and_then(Value::as_bool) {
            requests.push(ClientRequest::SetPartVisibility { part_ids: part_ids.clone(), visible });
        }
        if requests.is_empty() {
            return Err("give name, color, material or visible".into());
        }
        let mut after = before.clone();
        for r in &requests {
            after = self.snapshot_of(r)?;
        }
        let after = self.join_steps(before.undo_depth, after)?;
        let now = |id: &u32| after.parts.iter().find(|p| p.part_id == *id);
        Ok(match part_ids[..] {
            [id] => json!({ "part": now(&id).map(if self.detail { part_summary } else { part_brief }) }),
            _ => json!({ "parts_changed": part_ids.len() }),
        })
    }

    /// A material by name (built in, the user's own, or used in this document) or with its values.
    fn material(&mut self, snap: &DocumentSnapshot, v: &Value) -> Result<PartMaterial, String> {
        let Value::String(name) = v else {
            let known = ["name", "density_g_cm3", "youngs_modulus_mpa", "poisson_ratio", "yield_strength_mpa", "ultimate_strength_mpa"];
            if let Some(k) = v.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
                return Err(format!("material: unknown field {k:?}; it takes {}", known.join(", ")));
            }
            let m: PartMaterial = serde_json::from_value(v.clone()).map_err(|e| format!("material is a name or {{\"name\", \"density_g_cm3\"}} with optional values: {e}"))?;
            return m.problem().map_or(Ok(m), Err);
        };
        let of_the_document = || snap.parts.iter().chain(snap.part_catalog.iter().map(|c| &c.part)).filter_map(|p| p.material.clone());
        let fits = |m: &PartMaterial| m.name.eq_ignore_ascii_case(name.trim());
        if let Some(m) = PartMaterial::library().into_iter().chain(of_the_document()).find(fits) {
            return Ok(m);
        }
        let own: Vec<PartMaterial> = self
            .node_call(&ClientRequest::Materials(MaterialRequest::List))?
            .into_iter()
            .rev()
            .find_map(|f| if let ServerResponse::Materials(list) = f { Some(list) } else { None })
            .unwrap_or_default();
        let names: Vec<String> = own.iter().map(|m| m.name.clone()).collect();
        own.into_iter().find(fits).ok_or_else(|| {
            let mine = if names.is_empty() { String::new() } else { format!(" The user's own: {}.", names.join(", ")) };
            format!("unknown material {name:?}: take one from the list of set_part, or give {{\"name\": ..., \"density_g_cm3\": ...}}.{mine}")
        })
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
                if before.tabs.iter().any(|t| t.id == tab && t.kind.is_assembly()) {
                    return self.insert_subassembly(tab, args, &before);
                }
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
                    sub: None,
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
        Ok(json!({ "instance": made.map(|i| if self.detail { to_json(i) } else { instance_brief(i) }), "changes": self.changed(&before, &after) }))
    }

    fn insert_subassembly(&mut self, tab_id: u64, args: &Value, before: &DocumentSnapshot) -> ToolResult {
        let translation_mm = vec3_arg(args, "position_mm")?.unwrap_or_default();
        let rotation_deg = vec3_arg(args, "rotation_deg")?.unwrap_or_default();
        let after = self.snapshot_of(&ClientRequest::InsertSubassembly { tab_id, translation_mm, rotation_deg })?;
        let folder = after.folders.iter().find(|f| !before.folders.iter().any(|b| b.id == f.id));
        let made: Vec<Value> = after.assembly_instances.iter().filter(|i| i.sub.as_ref().is_some_and(|m| Some(m.group) == folder.map(|f| f.id))).map(instance_brief).collect();
        Ok(json!({ "folder_id": folder.map(|f| f.id), "name": folder.map(|f| &f.name), "instances": made }))
    }

    /// Groups rows of the tree; or changes, or empties, a folder that is there.
    fn set_folder(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let before = self.current()?;
        let id = args.get("folder_id").and_then(Value::as_u64).unwrap_or(0);
        let mut folder = match before.folders.iter().find(|f| f.id == id) {
            Some(f) if f.kind == "replicate" || f.kind.starts_with("subassembly:") => return Err(format!("\"{}\" belongs to its parts and cannot be changed", f.name)),
            Some(f) => f.clone(),
            None if id != 0 => return Err(format!("there is no folder {id}")),
            None => TreeFolder { id: 0, name: String::new(), kind: String::new(), item_ids: Vec::new(), collapsed: false },
        };
        for (key, kind) in [("features", "feature"), ("parts", "part"), ("instances", "instance")] {
            if args.get(key).is_none_or(Value::is_null) {
                continue;
            }
            let ids = id_list(args, key)?;
            let known = |id: &u64| match kind {
                "feature" => before.features.iter().any(|f| f.id() == *id),
                "part" => before.parts.iter().any(|p| u64::from(p.part_id) == *id),
                _ => before.assembly_instances.iter().any(|i| i.instance_id == *id),
            };
            if let Some(bad) = ids.iter().find(|id| !known(id)) {
                return Err(format!("there is no {kind} {bad} in this tab"));
            }
            if !folder.kind.is_empty() && folder.kind != kind {
                return Err(format!("a folder holds one kind of rows, this one {}s", folder.kind));
            }
            folder.kind = kind.into();
            folder.item_ids = ids;
        }
        if let Some(n) = str_arg(args, "name")? {
            folder.name = n.to_string();
        }
        if folder.kind.is_empty() || folder.name.trim().is_empty() {
            return Err("a new folder needs a name and features, parts or instances".into());
        }
        // A row is in one folder only.
        let mut requests: Vec<ClientRequest> = Vec::new();
        for f in before.folders.iter().filter(|f| f.id != folder.id && f.kind == folder.kind && f.item_ids.iter().any(|i| folder.item_ids.contains(i))) {
            let item_ids = f.item_ids.iter().copied().filter(|i| !folder.item_ids.contains(i)).collect();
            requests.push(ClientRequest::UpsertFolder { folder: TreeFolder { item_ids, ..f.clone() } });
        }
        requests.push(ClientRequest::UpsertFolder { folder: folder.clone() });
        let mut after = before.clone();
        for r in &requests {
            after = self.snapshot_of(r)?;
        }
        let after = self.join_steps(before.undo_depth, after)?;
        let made = after.folders.iter().find(|f| if folder.id != 0 { f.id == folder.id } else { !before.folders.iter().any(|b| b.id == f.id) });
        Ok(json!({ "folder": made.map(folder_brief) }))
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
            if let Some(p) = s.get("point_mm").filter(|_| kind == AssemblyMateKind::Ball) {
                let origin: [f64; 3] = serde_json::from_value(p.clone()).map_err(|_| format!("{key}.point_mm must be [x, y, z]"))?;
                let frame = MateFrame::new(origin, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
                let anchor = MateAnchor { kind: MateAnchorKind::PartFrame, fallback: frame, ..Default::default() };
                return Ok((id, frame, Some(anchor), false));
            }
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
            id: 0,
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
        Ok(json!({ "mate": made.map(mate_summary), "changes": self.changed(&before, &after) }))
    }

    fn export(&mut self, args: &Value) -> ToolResult {
        let Some(dir) = self.cfg.export_dir.clone() else {
            return Err("Exports are disabled: the operator must start inventia-mcp with --export-dir <dir>".into());
        };
        let name = str_arg(args, "file_name")?.ok_or("file_name is required")?;
        let ending = check_export_name(name)?;
        let snap = self.current()?;
        let part_ids: Vec<u32> = id_list(args, "part_ids")?.into_iter().map(|p| p as u32).collect();
        let sheet = args.get("tab_id").and_then(Value::as_u64);
        let faces = args.get("faces").and_then(Value::as_array).filter(|f| !f.is_empty());
        let path = export_path(&dir, name)?;
        let shown = path.to_string_lossy().into_owned();
        let request = match (ending, faces, sheet) {
            ("step", None, None) if snap.is_assembly || !snap.tabs.iter().any(|t| t.id == snap.active_tab_id && t.kind == StudioTabKind::PartStudio) => {
                return Err("STEP export works on a Part Studio: select one with get_snapshot(tab_id) first".into());
            }
            ("step", None, None) if part_ids.is_empty() => ClientRequest::ExportStep { path: shown },
            ("step", None, None) => ClientRequest::ExportSelectedStep { path: shown, part_ids },
            ("dxf", Some(list), None) => {
                let mut face_ids = Vec::new();
                for f in list {
                    match parse_ref(f.as_str().ok_or("faces takes \"part/face\" references")?)? {
                        GeomRef::Face { part, face } if snap.parts.iter().any(|p| p.part_id == part && p.mesh.faces.iter().any(|x| x.face_id == face)) => face_ids.push(face),
                        _ => return Err(format!("{f} is not a face of this tab")),
                    }
                }
                ClientRequest::ExportFaceDxf { path: shown, face_ids }
            }
            ("dxf" | "pdf", None, Some(tab_id)) => {
                self.snapshot_of(&ClientRequest::SelectTab { tab_id })?;
                let format = if ending == "pdf" { DrawingExportFormat::Pdf } else { DrawingExportFormat::Dxf };
                let r = self.write_file(&ClientRequest::ExportDrawing { path: shown, format });
                self.snapshot_of(&ClientRequest::SelectTab { tab_id: snap.active_tab_id })?;
                return r;
            }
            ("step", ..) => return Err("a .step file takes part_ids, not faces or tab_id".into()),
            ("pdf", ..) => return Err("a .pdf needs tab_id of a Drawing: make one with make_drawing".into()),
            _ => return Err("a .dxf needs faces (flat faces to cut) or tab_id of a Drawing".into()),
        };
        self.write_file(&request)
    }

    fn write_file(&mut self, request: &ClientRequest) -> ToolResult {
        let frames = self.node_call(request)?;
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
        [(k, Value::Object(o))] => (k.as_str(), modelling::everyday_words(k, o)),
        _ => return Err("feature must have exactly one key, the kind, e.g. {\"Extrude\": {...}}".into()),
    };
    let given = &given;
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
            other => match modelling::defaults(other, given) {
                Some(d) => d?,
                None => return Err(format!("{other:?} is not a feature kind this tool makes (Extrude, Revolve, Sweep, Loft, Hole, Fillet, Chamfer, Mirror, Boolean, Plane, Sketch, Surface, SheetMetal, Frame, Body); it must be a FeatureNode name")),
            },
        };
        let mut d = d.as_object().cloned().unwrap_or_default();
        // "Flange 1" says more than "SheetMetal 1".
        let label = match (kind, given.get("op").and_then(Value::as_str)) {
            ("Surface", Some(op)) => format!("Surface {op}"),
            ("SheetMetal", Some(op)) => format!("Sheet {op}"),
            ("Body", Some(op @ ("Linear" | "Circular"))) => format!("{op} pattern"),
            ("Body", Some(op)) => op.to_string(),
            _ => kind.to_string(),
        };
        d.insert("name".into(), json!(free_name(snap, &label)));
        d
    };
    let done = modelling::complete(snap, kind, given, &mut full)?;
    for (k, v) in given.iter().filter(|(k, _)| !done.contains(k)) {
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
    if given.get("target_parts").and_then(Value::as_array).is_some_and(|t| !t.is_empty()) && !given.contains_key("merge_all") && matches!(kind, "Extrude" | "Revolve" | "Sweep" | "Hole" | "Loft") {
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
    if let Some((k, fields)) = known.get(kind).and_then(|o| modelling::unknown_field(o, &done)) {
        return Err(format!("{kind}: unknown field {k:?}; it takes {}", fields.join(", ")));
    }
    if let Some(o) = known.get(kind).and_then(Value::as_object)
        && let Some(k) = given.keys().find(|k| !o.contains_key(*k) && !done.contains(k))
    {
        let fields: Vec<&str> = o.keys().map(String::as_str).collect();
        return Err(format!("{kind}: unknown field {k:?}; it takes {}", fields.join(", ")));
    }
    let part_known = |id: &u32| snap.parts.iter().any(|p| p.part_id == *id);
    let used: Vec<u32> = match &f {
        FeatureNode::Boolean(b) => b.targets.iter().chain(&b.tools).copied().collect(),
        FeatureNode::Mirror(m) => m.target_parts.clone(),
        FeatureNode::Extrude(e) if !e.merge_all => e.target_parts.clone(),
        FeatureNode::Hole(h) if !h.merge_all => h.target_parts.clone(),
        FeatureNode::Loft(l) if !l.merge_all => l.target_parts.clone(),
        FeatureNode::Body(b) => b.op.parts(),
        FeatureNode::SheetMetal(SheetMetalData { op: SheetMetalOp::FlatPattern { part_id, .. }, .. }) => vec![*part_id],
        FeatureNode::Surface(s) => match &s.op {
            SurfaceOp::Cut { targets, .. } => targets.clone(),
            SurfaceOp::Sew { parts, .. } => parts.clone(),
            SurfaceOp::Thicken { part_id, .. } => vec![*part_id],
            _ => vec![],
        },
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
fn changes(before: &DocumentSnapshot, after: &DocumentSnapshot, detail: bool) -> Value {
    let describe = if detail { part_summary } else { part_brief };
    let mut parts = Vec::new();
    for p in &after.parts {
        match before.parts.iter().find(|b| b.part_id == p.part_id) {
            None => parts.push(json!({ "added": describe(p) })),
            Some(b) if b.mesh != p.mesh => {
                let (v0, v1) = (b.mass_props.volume_mm3, p.mass_props.volume_mm3);
                parts.push(json!({ "changed": describe(p), "volume_change_mm3": geometry::r(v1 - v0) }));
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
    let mut moved: Vec<Value> = after
        .assembly_instances
        .iter()
        .filter(|i| before.assembly_instances.iter().find(|b| b.instance_id == i.instance_id).is_none_or(|b| moved_or_changed(b, i)))
        .map(|i| json!({ "instance_id": i.instance_id, "name": i.name, "position_mm": i.translation_mm.map(geometry::r), "rotation_deg": geometry::tidy_rotation(i.rotation_deg) }))
        .collect();
    let was_bad = |id: u64| before.active_tab_id == after.active_tab_id && before.assembly_mates.iter().any(|m| m.id == id && m.status.is_some());
    let (old_bad, bad): (Vec<_>, Vec<_>) = after.assembly_mates.iter().filter(|m| m.status.is_some()).partition(|m| was_bad(m.id));
    let mut mates: Vec<Value> = bad.into_iter().map(mate_summary).collect();
    let sketches: Vec<String> = after.features.iter().filter_map(|f| if let FeatureNode::Sketch(s) = f { sketch::unmet(s) } else { None }).collect();
    let ok = after.last_error.is_none() && sketches.is_empty() && !(after.is_assembly && !mates.is_empty());
    let mut o = json!({ "ok": ok, "part_count": after.parts.len() });
    if !detail && parts.len() > PARTS_NAMED {
        o["more_parts"] = json!(format!("{} parts changed, the first {PARTS_NAMED} are listed", parts.len()));
        parts.truncate(PARTS_NAMED);
    }
    if detail || !parts.is_empty() {
        o["parts"] = json!(parts);
    }
    if !gone.is_empty() {
        o["deleted_features"] = json!(gone);
    }
    if after.is_assembly {
        for (list, key, what) in [(&mut moved, "more_moved", "instances moved or changed"), (&mut mates, "more_problems", "mates have a problem")] {
            if !detail && list.len() > PARTS_NAMED {
                o[key] = json!(format!("{} {what}, the first {PARTS_NAMED} are listed", list.len()));
                list.truncate(PARTS_NAMED);
            }
        }
        if !old_bad.is_empty() {
            o["old_mate_problems"] = json!(format!("{} mates had a problem before this edit and still have it (get_snapshot with search \"PROBLEM\")", old_bad.len()));
        }
        if detail || !moved.is_empty() {
            o["moved_instances"] = json!(moved);
        }
        if detail || !mates.is_empty() {
            o["mate_problems"] = json!(mates);
        }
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

/// Whether an instance is somewhere else (more than the solver's rounding) or otherwise different.
fn moved_or_changed(a: &AssemblyInstance, b: &AssemblyInstance) -> bool {
    let far = |x: &[f64; 3], y: &[f64; 3], turn: bool| {
        x.iter().zip(y).any(|(x, y)| {
            let d = (x - y).abs();
            (if turn { d.rem_euclid(360.0).min(360.0 - d.rem_euclid(360.0)) } else { d }) > MOVED
        })
    };
    far(&a.translation_mm, &b.translation_mm, false)
        || far(&a.rotation_deg, &b.rotation_deg, true)
        || AssemblyInstance { translation_mm: b.translation_mm, rotation_deg: b.rotation_deg, ..a.clone() } != *b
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
    let gone: Vec<&str> = before.parts.iter().filter(|b| !after.parts.iter().any(|p| p.part_id == b.part_id)).map(|b| b.name.as_str()).collect();
    let cuts = touched.iter().any(|f| f.mode() == Some(ExtrudeMode::Remove) || matches!(f, FeatureNode::Hole(_)));
    if cuts && !gone.is_empty() && before.active_tab_id == after.active_tab_id {
        out.push(format!("The cut left nothing of {}. If that was not meant, limit it with target_parts or change its depth.", gone.join(", ")));
    }
    let is_new = |f: &FeatureNode| !before.features.iter().any(|b| b.id() == f.id());
    let (n0, n1) = (before.parts.len(), after.parts.len());
    // Whether this edit is meant to change how many parts there are.
    let expected = before.features.iter().any(|b| !after.features.iter().any(|f| f.id() == b.id()))
        || touched.iter().any(|f| f.changes_part_count());
    let adds = touched.iter().any(|f| is_new(f) && matches!(f, FeatureNode::Extrude(e) if e.mode == ExtrudeMode::Add));
    if n1 > n0 && n0 > 0 && adds {
        out.push("The added shape touches no part, so it became a part of its own.".to_string());
    } else if n0 > 0 && n1 != n0 && !expected && (!cuts || gone.is_empty()) && before.active_tab_id == after.active_tab_id && !after.is_assembly {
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

/// The kind of file (`step`, `dxf`, `pdf`) of a plain name: no folders, no leading dot, printable
/// ASCII only.
fn check_export_name(name: &str) -> Result<&'static str, String> {
    let lower = name.to_ascii_lowercase();
    let ok = !name.is_empty()
        && name.len() <= MAX_EXPORT_NAME
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' '))
        && !name.contains("..");
    let ending = [(".step", "step"), (".stp", "step"), (".dxf", "dxf"), (".pdf", "pdf")].into_iter().find(|(e, _)| lower.ends_with(e)).map(|(_, k)| k);
    ending.filter(|_| ok).ok_or_else(|| format!("{name:?} is not a plain .step, .dxf or .pdf file name (letters, digits, '.', '-', '_', space)"))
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

/// What usually matters about a part.
fn part_brief(p: &PartBody) -> Value {
    let mut o = json!({ "part_id": p.part_id, "name": p.name, "volume_mm3": geometry::r(p.mass_props.volume_mm3) });
    let b = geometry::bounds(p);
    if !b.is_null() {
        (o["min_mm"], o["size_mm"]) = (b["min_mm"].clone(), b["size_mm"].clone());
    }
    if let Some(m) = &p.material {
        o["material"] = json!(m.name);
        o["mass_g"] = json!(geometry::r(p.mass_props.volume_mm3 * m.density_g_cm3 / 1000.0));
    }
    if !p.visible {
        o["hidden"] = json!(true);
    }
    modelling::part_info(p, &mut o);
    o
}

fn folder_brief(f: &TreeFolder) -> Value {
    json!({ "folder_id": f.id, "name": f.name, "holds": f.kind, "ids": f.item_ids })
}

fn instance_brief(i: &AssemblyInstance) -> Value {
    let mut o = json!({
        "instance_id": i.instance_id, "name": i.name, "tab_id": i.source_tab_id, "part_id": i.source_part_id,
    });
    // Left out: in its own place, not turned.
    if i.translation_mm.iter().any(|v| v.abs() >= MOVED) {
        o["position_mm"] = json!(i.translation_mm.map(geometry::r));
    }
    if i.rotation_deg.iter().any(|v| v.abs() >= MOVED) {
        o["rotation_deg"] = json!(geometry::tidy_rotation(i.rotation_deg));
    }
    if let Some(m) = &i.sub {
        o["subassembly"] = json!(m.group);
    }
    for (key, on) in [("grounded", i.grounded), ("hidden", !i.visible)] {
        if on {
            o[key] = json!(true);
        }
    }
    o
}

fn variable_lines(s: &DocumentSnapshot) -> Vec<String> {
    s.variables
        .iter()
        .map(|v| {
            let value = format!("{}{}", geometry::r(v.value_mm), if v.is_angle { "deg" } else { "" });
            if v.expression == value || v.expression == format!("{value}mm") { format!("#{} = {value}", v.name) } else { format!("#{} = {} = {value}", v.name, v.expression) }
        })
        .collect()
}

/// One line about a feature: id, kind, name, and the numbers that make it.
fn feature_line(f: &FeatureNode) -> String {
    let full = to_json(f);
    let (kind, mut o) = full.as_object().and_then(|o| o.iter().next()).map(|(k, v)| (k.clone(), v.clone())).unwrap_or_default();
    let mut facts = Vec::new();
    // The fields of an operation read like the feature's own.
    if let Some((op, fields)) = o.get("op").and_then(Value::as_object).and_then(|x| x.iter().next()).map(|(k, v)| (k.clone(), v.clone())) {
        o = fields;
        o["op"] = json!(op);
    }
    match f {
        FeatureNode::Hole(h) => facts.push(h.thread.as_ref().map_or_else(|| format!("diameter_mm {}", h.diameter_mm), |t| t.size.clone())),
        FeatureNode::Loft(l) => facts.push(format!("{} sections", l.sections.len())),
        FeatureNode::Frame(x) => facts.push(x.profile.label()),
        _ => {}
    }
    if !matches!(f, FeatureNode::Extrude(_) | FeatureNode::Revolve(_) | FeatureNode::Sweep(_) | FeatureNode::Sketch(_)) && !f.used_sketches().is_empty() {
        facts.push(format!("sketches {:?}", f.used_sketches()));
    }
    if let FeatureNode::Sketch(s) = f {
        facts.push(match &s.plane {
            SketchPlaneRef::Datum(d) => format!("on {d:?}"),
            SketchPlaneRef::PlanarFace { source_face_id, .. } => format!("on face {source_face_id}"),
            SketchPlaneRef::CustomPlane { plane_id, .. } => format!("on plane {plane_id}"),
        });
        facts.push(format!("{} region(s)", s.regions.len()));
        facts.extend((!s.visible).then(|| "hidden".to_string()));
    }
    // A formula says more than the number it gives now.
    for (key, formula) in [("sketch_id", ""), ("profile_sketch_id", ""), ("path_sketch_id", ""), ("mode", ""), ("op", ""), ("depth_mm", "depth_expr"), ("offset_mm", "offset_expr"), ("angle_deg", ""), ("radius_mm", ""), ("dist1_mm", ""), ("length_mm", ""), ("width_mm", ""), ("thickness_mm", ""), ("distance_mm", ""), ("part_id", ""), ("parts", ""), ("target_parts", ""), ("targets", ""), ("tools", "")] {
        let v = o.get(formula).filter(|v| v.is_string()).or(o.get(key));
        if let Some(v) = v.filter(|v| !v.is_null() && **v != json!(0.0) && **v != json!([])) {
            facts.push(format!("{key} {}", v.as_str().map_or_else(|| v.to_string(), str::to_string)));
        }
    }
    format!("{} {kind} \"{}\": {}", f.id(), f.name(), facts.join(", "))
}

/// Closed regions of a sketch, without their outlines.
fn regions(s: &inventia_protocol::SketchData) -> Vec<Value> {
    s.regions
        .iter()
        .map(|g| json!({ "index": g.index, "area_mm2": geometry::r(g.area_mm2), "center": [geometry::r(g.centroid_uv.x), geometry::r(g.centroid_uv.y)], "holes": g.holes_ccw.len() }))
        .collect()
}

/// Where a sketch's x / y are in space.
fn frame(s: &inventia_protocol::SketchData) -> Value {
    let f = s.plane.frame();
    json!({ "origin_mm": geometry::r3(f.origin), "x_axis": geometry::r3(f.u_axis), "y_axis": geometry::r3(f.v_axis), "normal": geometry::r3(f.normal) })
}

/// A feature's JSON; a sketch's regions without their outlines, plus its plane's axes.
fn feature_summary(f: &FeatureNode) -> Value {
    let mut v = to_json(f);
    modelling::without_pins(&mut v);
    if let FeatureNode::Sketch(s) = f {
        v["Sketch"]["regions"] = json!(regions(s));
        v["Sketch"]["frame"] = frame(s);
        if let Some(o) = v["Sketch"].as_object_mut() {
            o.remove("closed_loops");
            o.remove("segments");
        }
    }
    v
}

/// Features and variables whose formulas still name one of `gone`.
fn users_of(gone: &[&str], s: &DocumentSnapshot, variables: &[inventia_math::StudioVariable]) -> Vec<String> {
    let uses = |text: &str| {
        gone.iter().any(|n| {
            let name = format!("#{n}");
            text.match_indices(&name).any(|(i, _)| !text[i + name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        })
    };
    let features = s.features.iter().filter(|f| uses(&to_json(f).to_string())).map(|f| format!("{:?} ({})", f.name(), f.id()));
    features.chain(variables.iter().filter(|v| uses(&v.expression)).map(|v| format!("#{}", v.name))).collect()
}

/// The part of long lists that is given.
struct Rows {
    /// Lower case.
    search: Option<String>,
    offset: usize,
    limit: usize,
}

impl Default for Rows {
    fn default() -> Self {
        Self { search: None, offset: 0, limit: ROWS }
    }
}

impl Rows {
    /// Puts the rows asked for into `o[key]`, and says what is missing.
    fn put(&self, o: &mut Value, key: &str, all: impl Iterator<Item = Value>) {
        let fits = |v: &Value| self.search.as_ref().is_none_or(|t| v.to_string().to_lowercase().contains(t));
        let all: Vec<Value> = all.filter(fits).collect();
        let total = all.len();
        let shown: Vec<Value> = all.into_iter().skip(self.offset).take(self.limit).collect();
        if shown.len() < total {
            let last = self.offset + shown.len();
            o["more"][key] = json!(if shown.is_empty() { format!("only {total}, none after {}", self.offset) } else { format!("{}-{last} of {total}", self.offset + 1) });
        }
        o[key] = json!(shown);
    }
}

/// What an agent needs from a tab: short, or with everything but meshes.
fn tab_summary(s: &DocumentSnapshot, detail: bool, rows: &Rows) -> Value {
    if detail {
        return snapshot_summary(s);
    }
    let tabs = s.tabs.iter().map(|t| json!({ "tab_id": t.id, "name": t.name, "kind": t.kind }));
    let mut o = json!({
        "document": s.document.as_ref().map(|d| &d.name),
        "active_branch": s.active_branch,
        "active_tab_id": s.active_tab_id,
        "tabs": tabs.collect::<Vec<_>>(),
        "undo_steps": s.undo_depth,
        "last_error": s.last_error,
    });
    if s.read_only {
        o["read_only"] = json!(true);
    }
    if !s.folders.is_empty() {
        rows.put(&mut o, "folders", s.folders.iter().map(folder_brief));
    }
    if s.is_assembly {
        o["is_assembly"] = json!(true);
        rows.put(&mut o, "instances", s.assembly_instances.iter().map(instance_brief));
        rows.put(&mut o, "mates", s.assembly_mates.iter().map(|m| Value::String(format!("{} {:?} \"{}\": {} - {}{}", m.id, m.kind, m.name, m.instance_a, m.instance_b, m.status.as_ref().map_or(String::new(), |p| format!(", PROBLEM: {p}"))))));
        let catalog = s.part_catalog.iter().filter(|c| c.instance_id.is_none());
        rows.put(&mut o, "insertable_parts", catalog.map(|c| json!({ "tab_id": c.tab_id, "part_id": c.part.part_id, "name": c.part.name })));
    } else if let Some(d) = &s.drawing {
        o["views"] = d.views.iter().map(|v| json!({ "id": v.id, "name": v.name, "scale": v.scale, "problem": s.drawing_views.iter().find(|g| g.view_id == v.id).and_then(|g| g.error.clone()) })).collect();
    } else if s.simulation.is_some() {
        o["study"] = study::study_summary(s, &s.simulation_run.clone().unwrap_or_default());
    } else {
        rows.put(&mut o, "features", s.features.iter().map(|f| json!(feature_line(f))));
        rows.put(&mut o, "parts", s.parts.iter().map(part_brief));
        o["variables"] = json!(variable_lines(s));
        let cuts = modelling::cut_list_lines(&s.parts);
        if !cuts.is_empty() {
            o["cut_list"] = json!(cuts);
        }
    }
    o
}

fn mate_summary(m: &AssemblyMateSpec) -> Value {
    json!({
        "mate_id": m.id, "name": m.name, "kind": m.kind, "instance_a": m.instance_a, "instance_b": m.instance_b,
        "offset_mm": m.offset_mm, "angle_deg": m.angle_deg, "facing": m.flipped, "problem": m.status,
    })
}

/// What an agent needs from a snapshot: everything but meshes and view-only runtime data.
fn snapshot_summary(s: &DocumentSnapshot) -> Value {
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
        "folders": s.folders.iter().map(folder_brief).collect::<Vec<_>>(),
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
