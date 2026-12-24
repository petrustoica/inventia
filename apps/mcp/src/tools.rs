//! MCP tools: `open_document`, `get_snapshot`, `upsert_feature`, `export_step`.
//!
//! Every tool is one node request. The node checks permissions itself (view / edit / export,
//! read-only versions, `validate()`); the gates here come first and never widen them: writes
//! are off unless the operator enabled them, a view-only document refuses edits before they
//! leave this process, Python and file-path features are never sent, and no vault document
//! management request (`CloudRequest` other than `OpenDocument`) exists here.

use std::path::{Path, PathBuf};

use inventia_protocol::cloud::{CloudRequest, CloudResponse, DocumentInfo, OpenTarget, Permissions, is_valid_doc_id, is_valid_object_hash};
use inventia_protocol::{ClientRequest, DocumentSnapshot, FeatureNode, ServerResponse};
use serde_json::{Value, json};

use crate::config::McpConfig;
use crate::node::NodeLink;

/// Names of the tools, in `tools/list` order.
pub const TOOL_NAMES: [&str; 4] = ["open_document", "get_snapshot", "upsert_feature", "export_step"];

/// Longest export file name accepted by `export_step`.
const MAX_EXPORT_NAME: usize = 128;

/// The `tools` array of a `tools/list` reply.
pub fn tool_definitions(cfg: &McpConfig) -> Value {
    let edits = if cfg.allow_edits { "" } else { " Disabled: start inventia-mcp with --allow-edits to enable it." };
    let export = match &cfg.export_dir {
        Some(d) => format!(" Files are written to {}.", d.display()),
        None => " Disabled: start inventia-mcp with --export-dir <dir> to enable it.".to_string(),
    };
    json!([
        {
            "name": "open_document",
            "title": "Open document",
            "description": "Open an Inventia document of the local node's signed-in user (needs view permission) and make it the target of the other tools. Opens the branch head (editable when you may edit) or, read-only, a named version or a commit. Returns the document, whether it is read-only, and a summary of the active tab.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "doc_id": { "type": "string", "description": "Document id (letters, digits, '-' or '_')." },
                    "branch": { "type": "string", "description": "Branch to open (default \"main\")." },
                    "version": { "type": "string", "description": "Named version to open read-only (instead of a branch)." },
                    "commit": { "type": "string", "description": "64-hex commit hash to open read-only (instead of a branch)." }
                },
                "required": ["doc_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_snapshot",
            "title": "Get snapshot",
            "description": "Summary of the open document's active tab (or of tab_id, which becomes active): tabs, features (full JSON, the format upsert_feature takes), parts with mass properties, variables, assembly instances, rebuild error, read-only flag. No meshes. Units: mm, angles in fields named *_deg are degrees, +Z is up.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tab_id": { "type": "integer", "minimum": 0, "description": "Tab to switch to first (ids from 'tabs')." }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "upsert_feature",
            "title": "Create or replace a feature",
            "description": format!("Create (id 0) or replace (existing id) one feature of the active tab and rebuild. 'feature' is the JSON of an Inventia FeatureNode, externally tagged by kind, e.g. {{\"Plane\": {{...}}}}; copy the shape of a feature from get_snapshot. Kinds: Plane, Sketch, Extrude, Revolve, Sweep, Fillet, Chamfer, Mirror, Boolean, Derived, AssemblySketch (CustomScript and ImportStep are refused). One undo step and one commit. Refused for read-only documents.{edits}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "feature": { "type": "object", "description": "FeatureNode JSON, e.g. {\"Plane\": {\"id\": 0, ...}}." }
                },
                "required": ["feature"],
                "additionalProperties": false
            }
        },
        {
            "name": "export_step",
            "title": "Export STEP",
            "description": format!("Export the active Part Studio as a STEP file (needs export permission on the document). 'file_name' is a plain name ending in .step or .stp.{export}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "file_name": { "type": "string", "description": "Plain file name, e.g. \"bracket.step\" (no folders)." }
                },
                "required": ["file_name"],
                "additionalProperties": false
            }
        }
    ])
}

/// Outcome of one tool call: `Ok` = result JSON, `Err` = message for the agent (`isError`).
pub type ToolResult = Result<Value, String>;

/// State of the tool runner across calls (one node connection, the open document).
pub struct Tools {
    cfg: McpConfig,
    link: Option<NodeLink>,
    /// Document bound on the current connection (a new connection starts with none).
    open_doc: Option<String>,
    /// View-only gate: the open document (or the target opened) may not be edited.
    read_only: bool,
}

impl Tools {
    pub fn new(cfg: McpConfig) -> Self {
        Self { cfg, link: None, open_doc: None, read_only: false }
    }

    pub fn config(&self) -> &McpConfig {
        &self.cfg
    }

    /// Run tool `name`. `None` = no such tool.
    pub fn call(&mut self, name: &str, args: &Value) -> Option<ToolResult> {
        Some(match name {
            "open_document" => self.open_document(args),
            "get_snapshot" => self.get_snapshot(args),
            "upsert_feature" => self.upsert_feature(args),
            "export_step" => self.export_step(args),
            _ => return None,
        })
    }

    fn node_call(&mut self, req: &ClientRequest) -> Result<Vec<ServerResponse>, String> {
        if self.link.is_none() {
            self.link = Some(NodeLink::connect(&self.cfg.node_addr)?);
            self.open_doc = None;
            self.read_only = false;
        }
        let Some(link) = self.link.as_mut() else { return Err("no node connection".into()) };
        let r = link.call(req);
        if r.is_err() {
            // A broken link loses the node's binding to the open document too.
            self.link = None;
            self.open_doc = None;
        }
        r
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
        let frames = self.node_call(&ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc_id.to_string(), target }))?;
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
        Ok(json!({
            "document": document_summary(&info),
            "target": target,
            "read_only": self.read_only,
            "snapshot": snapshot,
        }))
    }

    fn get_snapshot(&mut self, args: &Value) -> ToolResult {
        let req = match args.get("tab_id") {
            None | Some(Value::Null) => ClientRequest::GetSnapshot,
            Some(v) => ClientRequest::SelectTab { tab_id: v.as_u64().ok_or("tab_id must be a non-negative integer")? },
        };
        let frames = self.node_call(&req)?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        let snap = last_snapshot(&frames).ok_or("the node sent no snapshot")?;
        self.read_only = snap.read_only;
        Ok(snapshot_summary(snap))
    }

    fn upsert_feature(&mut self, args: &Value) -> ToolResult {
        if !self.cfg.allow_edits {
            return Err("Edits are disabled: the operator must start inventia-mcp with --allow-edits".into());
        }
        if self.open_doc.is_none() {
            return Err("No document is open: call open_document first".into());
        }
        if self.read_only {
            return Err("Read-only: this document (or the version / commit opened) cannot be edited".into());
        }
        let raw = args.get("feature").ok_or("feature is required")?;
        let feature: FeatureNode = serde_json::from_value(raw.clone()).map_err(|e| format!("feature is not a valid FeatureNode: {e}"))?;
        match &feature {
            FeatureNode::CustomScript(_) => return Err("Python custom-script features cannot be created through MCP".into()),
            FeatureNode::ImportStep(_) => return Err("STEP import features read files on this computer and cannot be created through MCP".into()),
            _ => {}
        }
        let requested_id = feature.id();
        let name = feature.name().to_string();
        let frames = self.node_call(&ClientRequest::UpsertFeature { feature })?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        let snap = last_snapshot(&frames).ok_or("the node sent no snapshot")?;
        self.read_only = snap.read_only;
        let feature_id = if requested_id != 0 {
            Some(requested_id)
        } else {
            snap.features.iter().rev().find(|f| f.name() == name).map(FeatureNode::id)
        };
        Ok(json!({ "feature_id": feature_id, "snapshot": snapshot_summary(snap) }))
    }

    fn export_step(&mut self, args: &Value) -> ToolResult {
        let Some(dir) = self.cfg.export_dir.clone() else {
            return Err("Exports are disabled: the operator must start inventia-mcp with --export-dir <dir>".into());
        };
        let name = str_arg(args, "file_name")?.ok_or("file_name is required")?;
        check_export_name(name)?;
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

/// What an agent needs from a snapshot: everything but meshes and view-only runtime data.
pub fn snapshot_summary(s: &DocumentSnapshot) -> Value {
    let parts: Vec<Value> = s
        .parts
        .iter()
        .map(|p| {
            json!({
                "part_id": p.part_id,
                "name": p.name,
                "visible": p.visible,
                "material": p.material.as_ref().map(|m| &m.name),
                "mass_props": p.mass_props,
            })
        })
        .collect();
    json!({
        "document": s.document.as_ref().map(document_summary),
        "read_only": s.read_only,
        "active_branch": s.active_branch,
        "active_tab_id": s.active_tab_id,
        "tabs": to_json(&s.tabs),
        "is_assembly": s.is_assembly,
        "features": to_json(&s.features),
        "parts": parts,
        "variables": to_json(&s.variables),
        "assembly_instances": to_json(&s.assembly_instances),
        "last_error": s.last_error,
        "rollback_before": s.rollback_before,
        "can_undo": s.can_undo,
        "can_redo": s.can_redo,
        "rebuild_ms": s.rebuild_ms,
    })
}

/// Serialize to JSON; a value that cannot be represented becomes an error string.
fn to_json<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or_else(|e| Value::String(format!("<not representable as JSON: {e}>")))
}
