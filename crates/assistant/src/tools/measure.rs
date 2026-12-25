//! `measure` and `check_overlaps`.

use inventia_math::DVec3;
use inventia_protocol::{AssemblyInstance, BodyPair, ClientRequest, DocumentSnapshot, ServerResponse};
use serde_json::{Value, json};

use super::find::{What, shape_of};
use super::geometry::{self, GeomRef, r, r3};
use super::{ToolResult, Tools, first_error, id_list, instance_part, parse_ref};

/// Where an instance stands.
pub fn placement(i: &AssemblyInstance) -> (glam::DMat3, DVec3) {
    let [x, y, z] = i.rotation_deg.map(f64::to_radians);
    (glam::DMat3::from_euler(glam::EulerRot::XYZ, x, y, z), DVec3::from_array(i.translation_mm))
}

/// What a direction belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Dir {
    Normal(DVec3),
    Axis(DVec3),
    None,
}

enum Thing {
    Body(u64),
    Place { at: DVec3, dir: Dir, about: Value },
}

fn thing(snap: &DocumentSnapshot, v: &Value) -> Result<Thing, String> {
    let instance = v.get("instance_id").and_then(Value::as_u64);
    let find = |id: u64| snap.assembly_instances.iter().find(|i| i.instance_id == id).ok_or_else(|| format!("there is no instance {id}"));
    let reference = match v {
        Value::Array(_) => {
            let p: [f64; 3] = serde_json::from_value(v.clone()).map_err(|_| "a point is [x, y, z]")?;
            return Ok(Thing::Place { at: DVec3::from_array(p), dir: Dir::None, about: json!({ "point": p }) });
        }
        Value::String(s) if snap.is_assembly => return Err(format!("in an Assembly say which instance: {{\"instance_id\": 1, \"at\": {s:?}}}")),
        Value::String(s) => s.as_str(),
        Value::Object(o) => match (o.get("at").and_then(Value::as_str), o.get("part_id").and_then(Value::as_u64)) {
            (Some(at), _) => at,
            (None, Some(p)) if !snap.is_assembly => return Ok(Thing::Body(p)),
            _ => return instance.map(Thing::Body).ok_or_else(|| BAD.to_string()),
        },
        _ => return Err(BAD.into()),
    };
    let placed = instance.map(find).transpose()?;
    let parts: Vec<_> = match placed {
        Some(i) => instance_part(snap, i).into_iter().cloned().collect(),
        None => snap.parts.clone(),
    };
    let (what, at, part) = match parse_ref(reference)? {
        GeomRef::Face { part, face } => {
            let p = parts.iter().find(|p| p.part_id == part).ok_or_else(|| format!("there is no part {part}"))?;
            let f = p.mesh.faces.iter().find(|f| f.face_id == face).ok_or_else(|| format!("{reference} does not exist (any more)"))?;
            (What::Face(f), geometry::face_centre(p, face).map(|c| c.0).unwrap_or_default(), p)
        }
        GeomRef::Edge { part, edge, local } => {
            let p = parts.iter().find(|p| p.part_id == part).ok_or_else(|| format!("there is no part {part}"))?;
            let e = geometry::find_edge(&parts, part, edge, local)?;
            (What::Edge(e), geometry::circle(e).map_or_else(|| geometry::midpoint(e), |c| c.0), p)
        }
    };
    let (kind, _, dir) = shape_of(part, what);
    let about = match what {
        What::Face(f) => geometry::describe_face(part, f),
        What::Edge(e) => geometry::describe_edge(part, e),
    };
    // A point on the axis serves better than the middle of the cylinder's skin.
    let at = match what {
        What::Face(f) => match f.kind {
            inventia_protocol::FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } => axis_origin + axis_dir * (at - axis_origin).dot(axis_dir),
            _ => at,
        },
        What::Edge(_) => at,
    };
    let (rot, t) = placed.map_or((glam::DMat3::IDENTITY, DVec3::ZERO), placement);
    let dir = match dir.map(|d| rot * d) {
        Some(d) if kind == "plane" => Dir::Normal(d),
        Some(d) => Dir::Axis(d),
        None => Dir::None,
    };
    Ok(Thing::Place { at: rot * at + t, dir, about })
}

const BAD: &str = "a and b are a face or edge reference, a point [x, y, z], {\"part_id\": 1}, or in an Assembly {\"instance_id\": 1} or {\"instance_id\": 1, \"at\": \"part/face\"}";

/// Distance that ignores where on a plane or along an axis the two are; `None` when they cross.
fn square_distance(delta: DVec3, a: Dir, b: Dir) -> Option<f64> {
    let off_axis = |d: DVec3| (delta - d * delta.dot(d)).length();
    let parallel = |p: DVec3, q: DVec3| p.dot(q).abs() > 0.99999;
    let square = |p: DVec3, q: DVec3| p.dot(q).abs() < 1e-5;
    match (a, b) {
        (Dir::Normal(n), Dir::Normal(m)) => parallel(n, m).then(|| delta.dot(n).abs()),
        (Dir::Normal(n), Dir::Axis(d)) | (Dir::Axis(d), Dir::Normal(n)) => square(n, d).then(|| delta.dot(n).abs()),
        (Dir::Axis(d), Dir::Axis(e)) if parallel(d, e) => Some(off_axis(d)),
        (Dir::Axis(d), Dir::Axis(e)) => Some(delta.dot(d.cross(e).normalize_or_zero()).abs()),
        (Dir::Normal(n), Dir::None) | (Dir::None, Dir::Normal(n)) => Some(delta.dot(n).abs()),
        (Dir::Axis(d), Dir::None) | (Dir::None, Dir::Axis(d)) => Some(off_axis(d)),
        (Dir::None, Dir::None) => Some(delta.length()),
    }
}

/// Pairs `check_overlaps` lists unless told otherwise, the deepest first.
const PAIRS_LISTED: usize = 20;

fn describe_overlap(o: &mut Value, p: &BodyPair) {
    o["depth_mm"] = json!(r(p.depth_mm));
    o["at_mm"] = json!(p.at_mm[0].map(r));
    if p.uncertain {
        o["uncertain"] = json!("they do overlap, but how much could not be computed exactly; depth is from the display meshes");
    } else {
        o["overlap_mm3"] = json!(r(p.overlap_mm3));
    }
}

impl Tools {
    pub(super) fn measure(&mut self, args: &Value) -> ToolResult {
        let snap = self.current()?;
        let a = thing(&snap, args.get("a").ok_or("a is required")?)?;
        let b = args.get("b").filter(|b| !b.is_null()).map(|b| thing(&snap, b)).transpose()?;
        match (a, b) {
            (Thing::Place { about, .. }, None) => Ok(about),
            (Thing::Body(id), None) => {
                let part = match snap.assembly_instances.iter().find(|i| snap.is_assembly && i.instance_id == id) {
                    Some(i) => instance_part(&snap, i),
                    None => snap.parts.iter().find(|p| u64::from(p.part_id) == id),
                };
                part.map(super::part_summary).ok_or_else(|| format!("there is no body {id}"))
            }
            (Thing::Body(a), Some(Thing::Body(b))) => {
                let (pairs, skipped) = self.inspect(vec![a, b], 1e9)?;
                let p = pairs.first().ok_or_else(|| {
                    if skipped.is_empty() { "a and b must be two different bodies of this tab".to_string() } else { format!("linked or configured parts cannot be measured: {}", skipped.join(", ")) }
                })?;
                Ok(if p.depth_mm > 0.0 {
                    let mut o = json!({ "overlap": true });
                    describe_overlap(&mut o, p);
                    o
                } else {
                    json!({ "overlap": false, "distance_mm": r(p.distance_mm), "closest_points_mm": [p.at_mm[0].map(r), p.at_mm[1].map(r)] })
                })
            }
            (Thing::Place { at: p, dir: da, .. }, Some(Thing::Place { at: q, dir: db, .. })) => {
                let delta = q - p;
                let mut o = json!({ "between_centers_mm": r(delta.length()), "delta_mm": r3(delta) });
                if let Some(d) = square_distance(delta, da, db) {
                    o["distance_mm"] = json!(r(d));
                }
                if let (Dir::Normal(u) | Dir::Axis(u), Dir::Normal(v) | Dir::Axis(v)) = (da, db) {
                    let between = u.dot(v).abs().min(1.0).acos().to_degrees();
                    // A plane's direction stands on it, an axis lies along it.
                    let mixed = matches!((da, db), (Dir::Normal(_), Dir::Axis(_)) | (Dir::Axis(_), Dir::Normal(_)));
                    o["angle_deg"] = json!(r(if mixed { 90.0 - between } else { between }));
                }
                Ok(o)
            }
            _ => Err("measure a body against a body, or a face, edge or point against another".into()),
        }
    }

    pub(super) fn check_overlaps(&mut self, args: &Value) -> ToolResult {
        let snap = self.current()?;
        let clearance = args.get("clearance_mm").and_then(Value::as_f64).unwrap_or(-1.0);
        let (pairs, skipped) = self.inspect(id_list(args, "ids")?, clearance)?;
        let name = |id: u64| {
            let instance = snap.assembly_instances.iter().find(|i| snap.is_assembly && i.instance_id == id).map(|i| i.name.clone());
            instance.or_else(|| snap.parts.iter().find(|p| u64::from(p.part_id) == id).map(|p| p.name.clone())).unwrap_or_default()
        };
        let side = |id: u64| json!({ "id": id, "name": name(id) });
        let min_depth = args.get("min_depth_mm").and_then(Value::as_f64).unwrap_or(0.01);
        let (mut over, mut close): (Vec<&BodyPair>, Vec<&BodyPair>) = pairs.iter().partition(|p| p.depth_mm > 0.0);
        let all = over.len();
        over.retain(|p| p.depth_mm >= min_depth);
        let shallow = all - over.len();
        over.sort_by(|a, b| b.depth_mm.total_cmp(&a.depth_mm));
        close.sort_by(|a, b| a.distance_mm.total_cmp(&b.distance_mm));
        let shown = args.get("limit").and_then(Value::as_u64).map_or(PAIRS_LISTED, |n| n as usize);
        let list = over.iter().take(shown).map(|p| {
            let mut o = json!({ "a": side(p.a), "b": side(p.b) });
            describe_overlap(&mut o, p);
            o
        });
        let mut o = json!({ "overlap_count": over.len(), "overlaps": list.collect::<Vec<_>>() });
        if over.len() > shown {
            o["not_listed"] = json!(format!("{} more, less deep; ask for them with limit", over.len() - shown));
        }
        if shallow > 0 {
            o["shallower_than_min_depth"] = json!(shallow);
        }
        if clearance >= 0.0 {
            o["closer_than_clearance_count"] = json!(close.len());
            o["closer_than_clearance"] = close.iter().take(shown).map(|p| json!({ "a": side(p.a), "b": side(p.b), "distance_mm": r(p.distance_mm), "at_mm": p.at_mm[0].map(r) })).collect();
        }
        if !skipped.is_empty() {
            o["not_checked"] = json!(skipped);
        }
        Ok(o)
    }

    fn inspect(&mut self, ids: Vec<u64>, clearance_mm: f64) -> Result<(Vec<BodyPair>, Vec<String>), String> {
        let frames = self.node_call(&ClientRequest::InspectBodies { ids, clearance_mm })?;
        let answer = frames.iter().find_map(|f| match f {
            ServerResponse::BodiesInspected { pairs, skipped } => Some((pairs.clone(), skipped.clone())),
            _ => None,
        });
        answer.ok_or_else(|| first_error(&frames).unwrap_or_else(|| "the node did not answer".into()))
    }
}
