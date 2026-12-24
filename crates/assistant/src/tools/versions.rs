//! `versions`: named versions, branches, merging and history of the open document.

use inventia_protocol::cloud::{CloudRequest, CloudResponse, MergeSide, OpenTarget};
use inventia_protocol::{ClientRequest, ServerResponse};
use serde_json::{Value, json};

use super::{ToolResult, Tools, first_error, str_arg};

pub const HELP: &str = "Versions and branches of the open document. action: list (branches, versions and the latest changes), create_version (name: a fixed point to come back to; open it with open_document), create_branch (name: a copy to try things on, which becomes the open one), switch_branch (name), merge (name = the branch whose changes are taken into the open one; prefer says which side wins where both changed the same thing).";
const HISTORY: u32 = 15;

impl Tools {
    fn cloud(&mut self, req: CloudRequest) -> Result<Vec<CloudResponse>, String> {
        let frames = self.node_call(&ClientRequest::Cloud(req))?;
        if let Some(e) = first_error(&frames) {
            return Err(e);
        }
        Ok(frames.into_iter().filter_map(|f| if let ServerResponse::Cloud(c) = f { Some(c) } else { None }).collect())
    }

    pub(super) fn versions(&mut self, args: &Value) -> ToolResult {
        let action = str_arg(args, "action")?.ok_or("action is required")?;
        self.need_document()?;
        if action == "list" {
            return self.list_versions();
        }
        self.edits_enabled()?;
        let name = str_arg(args, "name")?.map(str::trim).filter(|n| !n.is_empty()).ok_or("name is required")?.to_string();
        let doc = self.open_doc.clone().unwrap_or_default();
        match action {
            "create_version" => {
                self.may_edit()?;
                let description = str_arg(args, "description")?.unwrap_or_default().to_string();
                self.cloud(CloudRequest::CreateVersionAt { name: name.clone(), description, entry_id: None })?;
                Ok(json!({ "created_version": name }))
            }
            "create_branch" => {
                // The node opens the new branch by itself; opening it here keeps `target` right.
                let frames = self.node_call(&ClientRequest::CreateBranch { branch_name: name.clone(), from_entry_id: None })?;
                if let Some(e) = first_error(&frames) {
                    return Err(e);
                }
                self.open_target(&doc, OpenTarget::Branch(name))
            }
            "switch_branch" => self.open_target(&doc, OpenTarget::Branch(name)),
            "merge" => {
                self.may_edit()?;
                let into = self.current()?.active_branch;
                let prefer = match str_arg(args, "prefer")? {
                    None => None,
                    Some("theirs") => Some(MergeSide::Source),
                    Some("ours") => Some(MergeSide::Target),
                    Some(o) => return Err(format!("prefer {o:?}: use \"theirs\" (the branch being merged) or \"ours\" (the open one)")),
                };
                let preview = self.cloud(CloudRequest::PreviewMerge { source_branch: name.clone(), target_branch: into.clone() })?;
                let preview = preview.into_iter().find_map(|c| if let CloudResponse::MergePreview(p) = c { Some(p) } else { None }).ok_or("the node sent no preview")?;
                if preview.up_to_date {
                    return Ok(json!({ "merged": false, "reason": format!("{into} already has everything from {name}") }));
                }
                let both: Vec<&String> = preview.conflicts.iter().map(|c| &c.label).collect();
                if !both.is_empty() && prefer.is_none() {
                    return Err(format!("both branches changed {}. Nothing was merged: call again with prefer \"theirs\" ({name}) or \"ours\" ({into})", both.iter().map(|b| format!("{b:?}")).collect::<Vec<_>>().join(", ")));
                }
                let resolutions = preview.conflicts.iter().filter_map(|c| Some((c.key.clone(), prefer?))).collect();
                self.cloud(CloudRequest::Merge { source_branch: name, target_branch: into, resolutions })?;
                let after = self.snapshot_of(&ClientRequest::GetSnapshot)?;
                Ok(json!({ "merged": true, "taken_over": preview.incoming.iter().map(|c| &c.label).collect::<Vec<_>>(), "decided_by_prefer": both, "ok": after.last_error.is_none(), "error": after.last_error }))
            }
            other => Err(format!("unknown action {other:?} (list, create_version, create_branch, switch_branch, merge)")),
        }
    }

    fn list_versions(&mut self) -> ToolResult {
        let snap = self.current()?;
        let versions = self.cloud(CloudRequest::ListVersions)?.into_iter().find_map(|c| if let CloudResponse::Versions(v) = c { Some(v) } else { None });
        let history = self.cloud(CloudRequest::GetHistory { branch: None, before_entry_id: None, limit: HISTORY })?;
        let history = history.into_iter().find_map(|c| if let CloudResponse::History { entries, .. } = c { Some(entries) } else { None });
        Ok(json!({
            "open_branch": snap.active_branch,
            "branches": snap.branches.iter().map(|b| &b.name).collect::<Vec<_>>(),
            "versions": versions.unwrap_or_default().iter().map(|v| json!({ "name": v.name, "description": v.description, "branch": v.branch })).collect::<Vec<_>>(),
            "latest_changes": history.unwrap_or_default().iter().map(|h| format!("{} {}", h.timestamp_str, h.label)).collect::<Vec<_>>(),
        }))
    }
}
