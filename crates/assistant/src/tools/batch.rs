//! `batch`: many edits in one call and one undo step; later steps use what earlier ones made.

use std::collections::HashMap;

use inventia_protocol::ClientRequest;
use serde_json::{Map, Value, json};

use super::node::NodeLink;
use super::{ToolResult, Tools, changes};

/// Tools a batch may use: edits of the active tab. Scripts are read by the person one by one.
pub const STEPS: [&str; 7] = ["add_sketch", "upsert_feature", "set_variables", "set_part", "delete_items", "insert_part", "add_mate"];
const MAX_STEPS: usize = 200;

pub const HELP: &str = "Do many edits of the active tab in one call: much faster than one call each, and one undo step. Each step is {\"tool\": ..., \"args\": {...}, \"as\": \"name\"}. A later step uses what an earlier one made: \"$name\" is its id (feature, instance or mate) and \"$name.part\" the part it made or changed. Example: [{\"tool\": \"add_sketch\", \"as\": \"outline\", \"args\": {\"plane\": \"Top\", \"shapes\": [...]}}, {\"tool\": \"upsert_feature\", \"as\": \"body\", \"args\": {\"feature\": {\"Extrude\": {\"sketch_id\": \"$outline\", \"depth_mm\": 10}}}}, {\"tool\": \"upsert_feature\", \"args\": {\"feature\": {\"Fillet\": {\"radius_mm\": 2, \"edges\": {\"find\": {\"kind\": \"edge\", \"type\": \"line\", \"direction\": \"z\", \"made_by\": \"$body\"}}}}}}, {\"tool\": \"set_part\", \"args\": {\"part_id\": \"$body.part\", \"name\": \"Base\"}}]. When a step fails, everything the batch did is taken back and the answer names the step; with keep_on_error the steps before it stay.";

/// Puts what earlier steps made in place of `$name` and `$name.part`.
fn fill_in(v: &mut Value, made: &HashMap<String, Value>) -> Result<(), String> {
    match v {
        Value::String(s) if s.starts_with('$') => {
            // "$body.part/12" is a face of that part.
            let (name, rest) = s[1..].split_once('/').map_or((&s[1..], None), |(a, b)| (a, Some(b)));
            let value = made.get(name).ok_or_else(|| {
                let mut known: Vec<String> = made.keys().map(|k| format!("${k}")).collect();
                known.sort();
                format!("{s:?} is not known here; earlier steps made {}", if known.is_empty() { "nothing with a name".into() } else { known.join(", ") })
            })?;
            *v = rest.map_or_else(|| value.clone(), |r| json!(format!("{value}/{r}")));
        }
        Value::Array(a) => a.iter_mut().try_for_each(|x| fill_in(x, made))?,
        Value::Object(o) => o.values_mut().try_for_each(|x| fill_in(x, made))?,
        _ => {}
    }
    Ok(())
}

impl Tools {
    pub(super) fn batch(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let steps = args.get("steps").and_then(Value::as_array).filter(|s| !s.is_empty()).ok_or("steps is required")?;
        if steps.len() > MAX_STEPS {
            return Err(format!("at most {MAX_STEPS} steps"));
        }
        // Everything that can be wrong with the list itself, before anything is changed.
        for (i, s) in steps.iter().enumerate() {
            let tool = s.get("tool").and_then(Value::as_str).unwrap_or_default();
            if !STEPS.contains(&tool) {
                return Err(format!("step {}: tool must be one of {}", i + 1, STEPS.join(", ")));
            }
            if let Some(k) = s.as_object().and_then(|o| o.keys().find(|k| !["tool", "args", "as"].contains(&k.as_str()))) {
                return Err(format!("step {}: unknown field {k:?}; a step takes tool, args and as", i + 1));
            }
        }
        let keep = args.get("keep_on_error").and_then(Value::as_bool).unwrap_or(false);
        let before = self.current()?;
        let was_fine = before.last_error.is_none();
        self.in_batch = true;
        let mut made = HashMap::new();
        let mut done: Vec<Value> = Vec::new();
        let mut failed = None;
        for (i, s) in steps.iter().enumerate() {
            match self.batch_step(s, &mut made, was_fine) {
                Ok(mut o) => {
                    o.insert("step".into(), json!(i + 1));
                    done.push(Value::Object(o));
                }
                Err(e) => {
                    failed = Some(format!("step {} ({}): {e}", i + 1, s["tool"].as_str().unwrap_or_default()));
                    break;
                }
            }
        }
        self.in_batch = false;
        if let Some(e) = failed.as_ref().filter(|_| self.link.as_ref().is_some_and(NodeLink::is_owed)) {
            return Err(format!("{e}\nThe {} steps before it are done and stay. When this one is done too, send the steps after it as a new batch, with ids instead of $names. Done: {}", done.len(), json!(done)));
        }
        let after = self.current()?;
        if let Some(e) = failed {
            if !keep {
                self.undo_to(before.undo_depth)?;
                return Err(format!("{e}\nNothing was changed: the {} steps before it were taken back. Correct the step and send the batch again.", done.len()));
            }
            let after = self.join_steps(before.undo_depth, after)?;
            return Ok(json!({ "failed": e, "steps": done, "changes": changes(&before, &after, false), "hint": "The steps before the failed one stay (one undo step). Go on from there: use the ids above instead of $names." }));
        }
        let after = self.join_steps(before.undo_depth, after)?;
        Ok(json!({ "steps": done, "changes": changes(&before, &after, false) }))
    }

    fn batch_step(&mut self, step: &Value, made: &mut HashMap<String, Value>, was_fine: bool) -> Result<Map<String, Value>, String> {
        let mut args = step.get("args").cloned().unwrap_or_else(|| json!({}));
        fill_in(&mut args, made)?;
        let out = self.run(step["tool"].as_str().unwrap_or_default(), args)?.json;
        let ch = &out["changes"];
        if was_fine && ch["ok"] == false {
            return Err(ch["error"].as_str().unwrap_or("the model fails").to_string());
        }
        let id = ["/feature_id", "/instance/instance_id", "/mate/mate_id"].iter().find_map(|p| out.pointer(p).filter(|v| v.is_u64())).cloned();
        let touched = ch["parts"].as_array().and_then(|l| {
            let of = |key: &str| l.iter().find_map(|p| p[key].get("part_id").cloned());
            of("added").or_else(|| of("changed"))
        });
        let mut o = Map::new();
        if let Some(name) = step.get("as").and_then(Value::as_str) {
            let name = name.trim_start_matches('$');
            o.insert("as".into(), json!(name));
            made.insert(name.to_string(), id.clone().or(touched.clone()).unwrap_or(Value::Null));
            made.insert(format!("{name}.part"), touched.clone().unwrap_or(Value::Null));
        }
        for (k, v) in [("id", id), ("part_id", touched), ("warning", ch.get("warning").or(out.get("warning")).cloned())] {
            if let Some(v) = v {
                o.insert(k.into(), v);
            }
        }
        // Several regions: the next call may have to choose one.
        if let Some(r) = out.get("regions").filter(|r| r.as_array().is_some_and(|r| r.len() > 1)) {
            o.insert("regions".into(), r.clone());
        }
        Ok(o)
    }

    /// Takes edits back until the tab has `depth` undo steps again.
    pub(super) fn undo_to(&mut self, depth: u32) -> Result<(), String> {
        while self.last.as_ref().is_some_and(|s| s.can_undo && s.undo_depth > depth) {
            self.snapshot_of(&ClientRequest::Undo)?;
        }
        Ok(())
    }

    /// Makes one undo step of everything since the tab had `depth` of them.
    pub(super) fn join_steps(&mut self, depth: u32, after: inventia_protocol::DocumentSnapshot) -> Result<inventia_protocol::DocumentSnapshot, String> {
        if self.in_batch || after.undo_depth <= depth + 1 {
            return Ok(after);
        }
        self.snapshot_of(&ClientRequest::JoinUndoSteps { depth })
    }
}
