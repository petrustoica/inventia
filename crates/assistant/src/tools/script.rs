//! `add_script`: Python features. A script runs in the node without a sandbox, with the user's
//! rights, so new code is only sent (and thereby trusted) when `ToolsConfig::allow_scripts` is
//! set; the chat asks the user about each code first ([`super::script_to_review`]).

use inventia_protocol::{
    ClientRequest, CustomScriptData, CustomScriptManifest, CustomScriptParamDef, DocumentSnapshot, ExtrudeMode, FeatureNode, SketchPlaneRef,
};
use serde_json::{Value, json};

use super::{ToolResult, Tools, free_name, id_list, plane_arg, str_arg};

pub const HELP: &str = "Create a feature from Python code, or change the one with feature_id. Use it for shapes that sketches and features cannot make well (gears, threads, lattices, curves from a formula, many varied copies); prefer normal features otherwise, because a person can edit those by hand. Read script_api first. Give every size a person may want to change as a parameter. To fix or change a script pass feature_id with only what changes; without code, only the settings change. A failing script answers with the Python error and its line. One undo step.";

pub fn schema() -> Value {
    json!({
        "feature_id": { "type": "integer", "description": "Script feature to change (leave out to create one)." },
        "name": { "type": "string", "description": "What it makes, e.g. \"Spur gear\"." },
        "code": { "type": "string", "description": "The whole Python script." },
        "params": { "type": "array", "description": "Sizes the person can change later; the script reads them with cad.param(name, default).", "items": { "type": "object", "properties": {
            "name": { "type": "string", "description": "Python name, e.g. \"teeth\"." },
            "value": { "type": "number", "description": "Lengths in mm, angles in degrees." },
            "label": { "type": "string", "description": "Name shown to the person." },
            "unit": { "type": "string", "enum": ["mm", "deg", "bool", ""], "description": "\"\" = plain number." },
            "min": { "type": "number" },
            "max": { "type": "number" }
        }, "required": ["name", "value"], "additionalProperties": false } },
        "plane": { "type": "string", "description": "Plane the script's XY plane lies on: \"Top\" (default), \"Front\", \"Right\", a flat face \"part/face\" or a Plane feature's id." },
        "mode": { "type": "string", "enum": ["New", "Add", "Remove"], "description": "New (default) = separate parts, Add = join, Remove = cut out of the parts it touches." },
        "target_parts": { "type": "array", "items": { "type": "integer" }, "description": "Limit Add / Remove to these parts." }
    })
}

fn is_python_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The parameters in `args`, laid over the ones the script already has.
fn params(args: &Value, mut defs: Vec<CustomScriptParamDef>, values: &mut Vec<(String, f64)>) -> Result<Vec<CustomScriptParamDef>, String> {
    let list = match args.get("params") {
        None | Some(Value::Null) => return Ok(defs),
        Some(Value::Array(a)) => a,
        Some(_) => return Err("params must be a list".into()),
    };
    for p in list {
        let name = str_arg(p, "name")?.unwrap_or_default().to_string();
        if !is_python_name(&name) {
            return Err(format!("{name:?} is not a Python name"));
        }
        let number = |k: &str| match p.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_f64().filter(|x| x.is_finite()).map(Some).ok_or(format!("{k} of parameter {name} must be a number")),
        };
        let value = number("value")?.ok_or(format!("parameter {name} needs a value"))?;
        let old = defs.iter().position(|d| d.name == name);
        let mut def = old.map(|i| defs[i].clone()).unwrap_or_else(|| CustomScriptParamDef {
            name: name.clone(),
            label: name.replace('_', " "),
            default_val: value,
            min_val: if value < 0.0 { value * 10.0 } else { 0.0 },
            max_val: (value.abs() * 10.0).max(100.0),
            unit: "mm".into(),
        });
        if let Some(l) = str_arg(p, "label")? {
            def.label = l.to_string();
        }
        if let Some(u) = str_arg(p, "unit")? {
            def.unit = u.to_string();
        }
        (def.min_val, def.max_val) = (number("min")?.unwrap_or(def.min_val).min(value), number("max")?.unwrap_or(def.max_val).max(value));
        match old {
            Some(i) => defs[i] = def,
            None => defs.push(def),
        }
        match values.iter_mut().find(|(n, _)| *n == name) {
            Some(v) => v.1 = value,
            None => values.push((name, value)),
        }
    }
    Ok(defs)
}

/// The script's registered description, or one made from the feature's own values.
fn manifest_of(snap: &DocumentSnapshot, f: &CustomScriptData) -> CustomScriptManifest {
    snap.custom_scripts.iter().find(|m| m.uuid == f.script_uuid).cloned().unwrap_or_else(|| CustomScriptManifest {
        uuid: f.script_uuid.clone(),
        name: f.script_name.clone(),
        description: String::new(),
        author_email: String::new(),
        script_py: f.script_py.clone(),
        params: f
            .param_values
            .iter()
            .map(|(n, v)| CustomScriptParamDef { name: n.clone(), label: n.clone(), default_val: *v, min_val: v.min(0.0), max_val: v.abs().max(10.0) * 10.0, unit: String::new() })
            .collect(),
    })
}

impl Tools {
    pub(super) fn add_script(&mut self, args: &Value) -> ToolResult {
        if let Some(k) = args.as_object().and_then(|o| o.keys().find(|k| schema().get(k.as_str()).is_none())) {
            return Err(format!("unknown field {k:?}"));
        }
        let code = str_arg(args, "code")?;
        self.may_edit()?;
        if code.is_some() && !self.cfg.allow_scripts {
            return Err("Python scripts are not allowed here: the operator must start inventia-mcp with --allow-scripts".into());
        }
        if code.is_some_and(|c| !inventia_script::runtime::is_v2_script(c)) {
            return Err("the script must import inventia_py (\"import inventia_py as cad\"); see script_api".into());
        }
        let before = self.current()?;
        if before.is_assembly {
            return Err("the active tab is an Assembly; scripts make parts in a Part Studio: select one with get_snapshot(tab_id)".into());
        }
        let old = match args.get("feature_id").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => {
                let id = v.as_u64().ok_or("feature_id must be an id")?;
                let found = before.features.iter().find_map(|f| match f {
                    FeatureNode::CustomScript(s) if s.id == id => Some(s.clone()),
                    _ => None,
                });
                Some(found.ok_or_else(|| format!("feature {id} is not a script of this tab"))?)
            }
        };
        let name = str_arg(args, "name")?.map(str::trim).filter(|n| !n.is_empty());
        let (mut data, mut manifest) = match old {
            Some(s) => (s.clone(), manifest_of(&before, &s)),
            None => {
                let name = name.ok_or("name is required")?;
                let code = code.ok_or("code is required (or feature_id of an existing script)")?;
                let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
                let manifest = CustomScriptManifest {
                    uuid: format!("script-{stamp}"),
                    name: name.to_string(),
                    description: "Written by the AI assistant".into(),
                    author_email: String::new(),
                    script_py: code.to_string(),
                    params: Vec::new(),
                };
                let data = CustomScriptData {
                    id: 0,
                    name: free_name(&before, name),
                    script_uuid: manifest.uuid.clone(),
                    script_name: name.to_string(),
                    script_py: code.to_string(),
                    param_values: Vec::new(),
                    plane: SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
                    mode: ExtrudeMode::New,
                    target_parts: Vec::new(),
                    merge_all: true,
                };
                (data, manifest)
            }
        };
        if let (Some(n), true) = (name, data.id != 0) {
            data.name = n.to_string();
        }
        manifest.params = params(args, manifest.params, &mut data.param_values)?;
        if let Some(p) = args.get("plane").filter(|p| !p.is_null()) {
            data.plane = plane_arg(&before, p)?;
        }
        if let Some(m) = args.get("mode").filter(|m| !m.is_null()) {
            data.mode = serde_json::from_value(m.clone()).map_err(|_| "mode must be New, Add or Remove")?;
        }
        if args.get("target_parts").is_some_and(|t| !t.is_null()) {
            data.target_parts = id_list(args, "target_parts")?.into_iter().map(|p| p as u32).collect();
            data.merge_all = data.target_parts.is_empty();
        }
        if let Some(code) = code {
            data.script_py = code.to_string();
            manifest.script_py = code.to_string();
            // Saves it in the document's Scripts menu and lets exactly this code run here.
            self.snapshot_of(&ClientRequest::RegisterCustomScript { manifest })?;
        }
        let mut out = self.send_feature(&before, FeatureNode::CustomScript(data))?;
        // The caller has the code: do not repeat it.
        if let Some(s) = out.pointer_mut("/feature/CustomScript").and_then(Value::as_object_mut) {
            s.remove("script_py");
        }
        let blocked = self.last.as_ref().is_some_and(|s| out["feature_id"].as_u64().is_some_and(|id| s.untrusted_scripts.contains(&id)));
        if blocked {
            out["changes"]["ok"] = json!(false);
            out["changes"]["error"] = json!("The person has not trusted this script on this computer, so it did not run.");
        }
        Ok(out)
    }
}
