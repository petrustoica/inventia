//! Search for faces and edges by what they are ("vertical edges longer than 10 mm", "the top
//! face", "edges made by feature X"): the filters of `get_geometry`, and `{"find": {...}}` in
//! place of a reference in any other tool.

use inventia_math::DVec3;
use inventia_protocol::scene::FaceSurfaceKind;
use inventia_protocol::{DocumentSnapshot, EdgePolyline, FaceDescriptor, PartBody};
use serde_json::{Value, json};

use super::geometry::{self, r};

/// How a search is written, for the tools' descriptions.
pub const FIND_HELP: &str = "Wherever a tool takes a face or edge reference you may write {\"find\": {...}} instead: kind \"face\" or \"edge\", part_ids, type (plane, cylinder, curved; line, circle, arc, curve), direction (\"z\" = along z either way, \"+z\" / \"-z\" = a face looking that way), extreme (\"+z\" = only the ones furthest up), at ({\"z\": 10} = centre at that height), near ([x, y, z] = closest first), min / max (length in mm for edges, area in mm2 for faces), radius_mm, made_by (feature id or name), limit. Vertical edges: {\"find\": {\"kind\": \"edge\", \"type\": \"line\", \"direction\": \"z\"}}. Top face: {\"find\": {\"kind\": \"face\", \"direction\": \"+z\", \"extreme\": \"+z\"}}.";

const FIELDS: [&str; 13] =
    ["kind", "part_ids", "type", "direction", "extreme", "at", "near", "min", "max", "radius_mm", "made_by", "limit", "name"];
/// Arguments that hold a list of references.
const LISTS: [&str; 6] = ["edges", "path_edges", "selected_faces", "highlight", "faces", "fixed"];
/// Coordinates closer than this (mm) are the same; display meshes are `f32`.
const SAME_MM: f64 = 0.02;

/// The filter fields, for a tool's input schema.
pub fn schema() -> Value {
    json!({
        "part_ids": { "type": "array", "items": { "type": "integer" }, "description": "Only these parts (default: all)." },
        "kind": { "type": "string", "enum": ["face", "edge"], "description": "Only faces or only edges." },
        "type": { "type": "string", "enum": ["plane", "cylinder", "curved", "line", "circle", "arc", "curve"] },
        "direction": { "description": "\"x\", \"y\", \"z\" (either way), \"+z\", \"-z\", ... (faces looking that way) or [x, y, z]." },
        "extreme": { "type": "string", "description": "\"+z\" = only those furthest up, \"-x\" = furthest left, ..." },
        "at": { "type": "object", "description": "Centre at these coordinates, e.g. {\"z\": 10}." },
        "near": { "type": "array", "items": { "type": "number" }, "minItems": 3, "maxItems": 3, "description": "Closest to this point first." },
        "min": { "type": "number", "description": "Shortest edge (mm) / smallest face (mm2)." },
        "max": { "type": "number", "description": "Longest edge (mm) / largest face (mm2)." },
        "radius_mm": { "type": "number" },
        "made_by": { "description": "Feature id or name: only what that feature made." },
        "limit": { "type": "integer", "minimum": 1 }
    })
}

#[derive(Clone, Copy)]
pub enum What<'a> {
    Face(&'a FaceDescriptor),
    Edge(&'a EdgePolyline),
}

/// A face or edge that fits.
pub struct Hit<'a> {
    pub part: &'a PartBody,
    pub what: What<'a>,
    /// Area (mm2) or length (mm).
    size: f64,
    centre: DVec3,
}

impl Hit<'_> {
    pub fn token(&self) -> String {
        match self.what {
            What::Face(f) => geometry::face_token(self.part.part_id, f.face_id),
            What::Edge(e) => geometry::edge_token(self.part.part_id, e),
        }
    }

    /// One line an agent can read: reference, type, size, direction, place.
    pub fn line(&self) -> String {
        let at = [r(self.centre.x), r(self.centre.y), r(self.centre.z)].map(|v| v.to_string()).join(",");
        let (kind, radius, dir) = shape_of(self.part, self.what);
        let radius = radius.map_or(String::new(), |x| format!(" r{}", r(x)));
        let dir = dir.map_or(String::new(), |d| format!(" {}", direction_text(d, matches!(self.what, What::Edge(_)) && kind == "line" || kind == "cylinder")));
        let unit = if matches!(self.what, What::Face(_)) { "mm2" } else { "mm" };
        format!("{} {kind}{radius} {}{unit}{dir} at {at}", self.token(), r(self.size))
    }
}

/// "+z", "z" when the sign means nothing, or the vector.
fn direction_text(d: DVec3, unsigned: bool) -> String {
    for (axis, name) in [(DVec3::X, 'x'), (DVec3::Y, 'y'), (DVec3::Z, 'z')] {
        if d.dot(axis).abs() > 0.99999 {
            return if unsigned { name.to_string() } else { format!("{}{name}", if d.dot(axis) > 0.0 { '+' } else { '-' }) };
        }
    }
    format!("({},{},{})", r(d.x), r(d.y), r(d.z))
}

/// Type, radius and direction: normal, axis, or the way a line runs.
pub fn shape_of(p: &PartBody, what: What) -> (&'static str, Option<f64>, Option<DVec3>) {
    match what {
        What::Face(f) => match f.kind {
            FaceSurfaceKind::Plane { normal, .. } => ("plane", None, Some(normal.normalize_or_zero())),
            FaceSurfaceKind::Cylinder { axis_dir, radius_mm, .. } => ("cylinder", Some(radius_mm), Some(axis_dir.normalize_or_zero())),
            FaceSurfaceKind::Other => ("curved", None, None),
        },
        What::Edge(e) => {
            let (a, b) = geometry::ends(e);
            if let Some((_, radius, axis)) = geometry::circle(e) {
                let kind = if (a - b).length() < 1e-3 { "circle" } else { "arc" };
                (kind, Some(radius), Some(geometry::rim_outward(p, e).unwrap_or(axis)))
            } else if ((b - a).length() - geometry::length(e)).abs() < 1e-3 {
                ("line", None, Some((b - a).normalize_or_zero()))
            } else {
                ("curve", None, None)
            }
        }
    }
}

/// "+z" -> (unit vector, sign matters).
fn axis(text: &str) -> Option<(DVec3, bool)> {
    let (sign, name) = match text.split_at_checked(1)? {
        ("+", n) => (Some(1.0), n),
        ("-", n) => (Some(-1.0), n),
        _ => (None, text),
    };
    let v = match name {
        "x" | "X" => DVec3::X,
        "y" | "Y" => DVec3::Y,
        "z" | "Z" => DVec3::Z,
        _ => return None,
    };
    Some((v * sign.unwrap_or(1.0), sign.is_some()))
}

fn vector(v: &Value) -> Option<DVec3> {
    serde_json::from_value::<[f64; 3]>(v.clone()).ok().map(DVec3::from_array)
}

/// Parts a search looks at: the tab's own, or those an Assembly shows.
pub fn parts(snap: &DocumentSnapshot) -> Vec<&PartBody> {
    if snap.is_assembly { snap.part_catalog.iter().filter(|c| c.instance_id.is_none()).map(|c| &c.part).collect() } else { snap.parts.iter().collect() }
}

/// Every face and edge that fits `filter`: largest first (closest first with `near`), before `limit`.
/// `inside` = only this part.
pub fn search<'a>(snap: &'a DocumentSnapshot, filter: &Value, inside: Option<&'a PartBody>) -> Result<Vec<Hit<'a>>, String> {
    let given = filter.as_object().ok_or("find takes an object, e.g. {\"kind\": \"edge\", \"direction\": \"z\"}")?;
    if let Some(k) = given.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(format!("unknown field {k:?} in a search; it takes {}", FIELDS[..12].join(", ")));
    }
    let get = |k: &str| given.get(k).filter(|v| !v.is_null());
    let number = |k: &str| get(k).map(|v| v.as_f64().ok_or_else(|| format!("{k} must be a number"))).transpose();
    let text = |k: &str| get(k).map(|v| v.as_str().ok_or_else(|| format!("{k} must be a string"))).transpose();
    let wanted: Vec<u64> = super::id_list(filter, "part_ids")?;
    let kind = text("kind")?;
    if kind.is_some_and(|k| k != "face" && k != "edge") {
        return Err("kind must be \"face\" or \"edge\"".into());
    }
    let ty = text("type")?;
    let direction = match get("direction") {
        None => None,
        Some(Value::String(s)) => Some(axis(s).ok_or_else(|| format!("direction {s:?}: use \"x\", \"+z\", ... or [x, y, z]"))?),
        Some(v) => Some((vector(v).map(DVec3::normalize_or_zero).filter(|d| *d != DVec3::ZERO).ok_or("direction must be \"x\", \"+z\", ... or [x, y, z]")?, true)),
    };
    let extreme = text("extreme")?.map(|s| axis(s).map(|a| a.0).ok_or_else(|| format!("extreme {s:?}: use \"+z\", \"-x\", ..."))).transpose()?;
    let near = get("near").map(|v| vector(v).ok_or("near must be [x, y, z]")).transpose()?;
    let (min, max, radius) = (number("min")?, number("max")?, number("radius_mm")?);
    let made_by = match get("made_by") {
        None => None,
        Some(v) => {
            let feature = snap.features.iter().find(|f| Some(f.id()) == v.as_u64() || Some(f.name()) == v.as_str());
            Some(feature.map(|f| f.id()).or(v.as_u64()).ok_or_else(|| format!("made_by: there is no feature {v} in this tab"))?)
        }
    };
    let mut at = Vec::new();
    if let Some(o) = get("at") {
        for (k, v) in o.as_object().ok_or("at must be like {\"z\": 10}")? {
            let (a, _) = axis(k).ok_or("at must be like {\"z\": 10}")?;
            at.push((a, v.as_f64().ok_or("at must be like {\"z\": 10}")?));
        }
    }

    let mut hits = Vec::new();
    let bodies = inside.map_or_else(|| parts(snap), |p| vec![p]);
    if let Some(id) = wanted.iter().find(|id| !bodies.iter().any(|b| u64::from(b.part_id) == **id)) {
        return Err(format!("there is no part {id} here"));
    }
    for p in bodies.into_iter().filter(|p| wanted.is_empty() || wanted.contains(&u64::from(p.part_id))) {
        let faces = p.mesh.faces.iter().filter(|_| kind != Some("edge")).map(What::Face);
        let edges = p.mesh.edges.iter().filter(|e| kind != Some("face") && e.points_mm.len() >= 2).map(What::Edge);
        for what in faces.chain(edges) {
            let (size, made) = match what {
                What::Face(f) => (f.area_mm2, made_by.is_none_or(|m| p.mesh.face_made_by(f.face_id, m))),
                What::Edge(e) => (geometry::length(e), made_by.is_none_or(|m| made_edge(snap, p, e.local_edge_index, m))),
            };
            if !made || min.is_some_and(|m| size < m - 1e-3) || max.is_some_and(|m| size > m + 1e-3) {
                continue;
            }
            let (t, rad, dir) = shape_of(p, what);
            let turned = |(want, signed): (DVec3, bool)| {
                dir.is_some_and(|d| if signed && t != "line" && t != "cylinder" { d.dot(want) > 0.9999 } else { d.dot(want).abs() > 0.9999 })
            };
            if ty.is_some_and(|w| w != t) || radius.is_some_and(|w| rad.is_none_or(|x| (x - w).abs() > SAME_MM)) || !direction.is_none_or(turned) {
                continue;
            }
            let centre = match what {
                What::Face(f) => geometry::face_centre(p, f.face_id).map(|c| c.0).unwrap_or_default(),
                What::Edge(e) => geometry::circle(e).map_or_else(|| geometry::midpoint(e), |c| c.0),
            };
            if at.iter().all(|(a, v)| (centre.dot(*a) - v).abs() < SAME_MM) {
                hits.push(Hit { part: p, what, size, centre });
            }
        }
    }
    if let Some(dir) = extreme {
        let top = hits.iter().map(|h| h.centre.dot(dir)).fold(f64::NEG_INFINITY, f64::max);
        hits.retain(|h| h.centre.dot(dir) > top - SAME_MM);
    }
    match near {
        Some(p) => hits.sort_by(|a, b| (a.centre - p).length().total_cmp(&(b.centre - p).length())),
        None => hits.sort_by(|a, b| b.size.total_cmp(&a.size)),
    }
    Ok(hits)
}

pub fn limit(filter: &Value) -> Option<usize> {
    filter.get("limit").and_then(Value::as_u64).map(|n| n as usize)
}

fn finder(v: &Value) -> Option<&Value> {
    v.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("find"))
}

pub fn used_in(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.iter().any(used_in),
        Value::Object(o) => finder(v).is_some() || o.values().any(used_in),
        _ => false,
    }
}

/// Replaces every `{"find": ...}` in `v` by the references it finds.
pub fn expand(snap: &DocumentSnapshot, v: &mut Value, inside: Option<&PartBody>) -> Result<(), String> {
    let found = |f: &Value, inside: Option<&PartBody>| -> Result<Vec<String>, String> {
        let hits = search(snap, f, inside)?;
        if hits.is_empty() {
            return Err(format!("nothing fits the search {f}; list what there is with get_geometry"));
        }
        Ok(hits.iter().take(limit(f).unwrap_or(usize::MAX)).map(Hit::token).collect())
    };
    match v {
        Value::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for mut x in std::mem::take(a) {
                if let Some(f) = finder(&x) {
                    out.extend(found(f, inside)?.into_iter().map(Value::String));
                } else {
                    expand(snap, &mut x, inside)?;
                    out.push(x);
                }
            }
            *a = out;
        }
        Value::Object(o) => {
            let instance = o.get("instance_id").and_then(Value::as_u64).and_then(|id| snap.assembly_instances.iter().find(|i| i.instance_id == id));
            let inside = instance.and_then(|i| super::instance_part(snap, i)).or(inside);
            for (k, x) in o.iter_mut() {
                let Some(f) = finder(x) else {
                    expand(snap, x, inside)?;
                    continue;
                };
                let list = found(f, inside)?;
                *x = if LISTS.contains(&k.as_str()) {
                    json!(list)
                } else if let [one] = list.as_slice() {
                    json!(one)
                } else {
                    let first = list.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
                    return Err(format!("{k} takes one reference, but {} fit the search: {first}. Narrow it (extreme, near, at) or add \"limit\": 1", list.len()));
                };
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether `feature` made an edge: it made a face beside it, and no later feature made the other.
fn made_edge(snap: &DocumentSnapshot, p: &PartBody, edge: u32, feature: u64) -> bool {
    let place = |id: u64| snap.features.iter().position(|f| f.id() == id);
    let makers = || p.mesh.makers_of_edge(edge);
    makers().any(|m| m == feature) && makers().all(|m| place(m) <= place(feature))
}
