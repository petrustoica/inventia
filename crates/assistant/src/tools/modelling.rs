//! Short forms of the Hole, Loft, Surface, SheetMetal, Frame and Body features: flat fields, references
//! as strings, screws and profiles by name.

use inventia_math::DVec3;
use inventia_protocol::{BRepSceneMesh, DocumentSnapshot, FaceSurfaceKind, FRAME_PROFILES, HoleFit, HoleStyle, PartBody, SCREW_SIZES, ScrewSize, SheetParams, cut_list};
use serde_json::{Map, Value, json};

use super::{GeomRef, geometry, parse_ref, plane_arg, to_json};

pub const HELP: &str = r##"
{"Hole": {"sketch_id": 5, "screw": "M6", "fit": "Normal", "head": "Counterbore"}}: drills at the free points and circle centres of the sketch (points: [0, 2] = only those), or {"plane": "1/3", "at_mm": [[x, y, z], ...]} = at places in model coordinates on a flat face. diameter_mm, or screw M2 to M30 with fit Close, Normal, Loose or Tapped (thread drill size, thread noted). head: Plain, Counterbore, Countersink. Through unless depth_mm (tip_angle_deg 118). Goes into the plane; flip: true = the other way.
{"Loft": {"sections": [5, "1/3", {"sketch_id": 6, "region": 1}]}}: two or more sketches, flat faces or, as the first or last one, a tip {"sketch_id": 7, "point": 0}. ruled: true = straight between sections; surface: true = a skin instead of a solid; mode as for Extrude.
{"Surface": {"op": "Extrude", "curves": 5, "depth_mm": 20}}: parts without thickness. curves and path: a sketch id, {"sketch_id": 5, "curve_ids": [1, 2]} or edges ["1/4/0"]; open outlines are fine. Other ops: Revolve (curves, axis, angle_deg), Sweep (curves, path), Fill (curves: a closed border), Offset (faces ["1/3"], distance_mm, 0 = copy in place), Cut (targets [1], tool: a plane or {"part_id": 2}, keep Both, Front or Back; also splits solids), Thicken (part_id, thickness_mm, symmetric, mode) makes a solid, Sew (parts [1, 2], tolerance_mm): a closed skin becomes a solid.
{"SheetMetal": {"op": "Base", "sketch_id": 5, "thickness_mm": 2, "radius_mm": 2}} = plate; Contour (sketch_id of an open chain of lines, width_mm, thickness_mm, radius_mm) = folded strip with the corners as bends; Flange (edges, length_mm = outside height, angle_deg 90, inside: true keeps the plate's outside size, gap_start_mm, gap_end_mm, flip) folds walls up from edges, towards the face the edge is on: take the edges of the upper face to fold up; FlatPattern (part_id) adds the unfolded part beside it: export its top face as .dxf, bends are on BEND layers. Make holes and cuts before or after folding, the flat pattern has them all.
{"Frame": {"paths": [5], "profile": "Square tube 40x40x3", "corner": "Miter"}}: one part per straight sketch line or edge; or lines_mm [[[x, y, z], [x, y, z]], ...] without a sketch. corner Miter, Butt or None; members that end on another one stop against it. rotation_deg turns the profile. get_snapshot then has the cut_list.
{"Body": {"op": "Shell", "faces": ["1/3"], "thickness_mm": 2}}: hollows a part out, the faces stay open (or part_id alone = closed); outside: true = wall outwards. Move (parts [1], by_mm [x, y, z], axis and angle_deg, copy: true keeps the original: about the axis first, then by_mm). Delete (parts). Linear (parts or features to repeat, axis "X", spacing_mm, count with the original, optional axis2, spacing2_mm, count2 for a grid) and Circular (parts or features, axis, count, angle_deg 360 = all around): features are ids of holes, cuts and ribs, better than drawing each one; join: true makes copied parts one with the original. axis: X, Y, Z, {"SketchLine": {"sketch_id": 5, "curve_id": 1}}, a straight edge "1/4/0", a round face "1/3" or {"Custom": {"origin_mm": [0, 0, 0], "dir": [0, 0, 1]}}. Copies keep material and colour."##;
const BODY_OPS: [&str; 5] = ["Shell", "Move", "Delete", "Linear", "Circular"];

const SURFACE_OPS: [&str; 8] = ["Extrude", "Revolve", "Sweep", "Fill", "Offset", "Cut", "Thicken", "Sew"];
const SHEET_OPS: [&str; 4] = ["Base", "Contour", "Flange", "FlatPattern"];

/// Other obvious ways to write a value: axis "Z" for "WorldZ", a hole's style by its name alone.
pub fn everyday_words(kind: &str, given: &Map<String, Value>) -> Map<String, Value> {
    let mut o = given.clone();
    if let Some(a) = o.get("axis").and_then(Value::as_str).map(str::to_uppercase).filter(|a| matches!(a.as_str(), "X" | "Y" | "Z")) {
        o.insert("axis".into(), json!(format!("World{a}")));
    }
    if kind == "Hole" && !o.contains_key("head") && o.get("style").is_some_and(Value::is_string) {
        let style = o.remove("style").unwrap_or_default();
        o.insert("head".into(), style);
    }
    o
}

/// Default fields of a new feature; `None`: not one of the kinds here.
pub fn defaults(kind: &str, given: &Map<String, Value>) -> Option<Result<Value, String>> {
    Some(match kind {
        "Hole" => Ok(json!({ "diameter_mm": 0.0, "target_parts": [] })),
        "Loft" => Ok(json!({ "sections": [], "mode": "New", "target_parts": [] })),
        "Frame" => Ok(json!({ "corner": "Miter" })),
        "Surface" | "SheetMetal" | "Body" => {
            let ops: &[&str] = match kind {
                "Surface" => &SURFACE_OPS,
                "Body" => &BODY_OPS,
                _ => &SHEET_OPS,
            };
            let op = given.get("op").and_then(Value::as_str).unwrap_or_default();
            let fields = match op {
                "Revolve" => json!({ "angle_deg": 360.0 }),
                "Offset" => json!({ "distance_mm": 0.0 }),
                "Thicken" => json!({ "mode": "New" }),
                "Sew" => json!({ "tolerance_mm": 0.01 }),
                "Flange" => json!({ "angle_deg": 90.0 }),
                "Move" => json!({ "axis": "WorldZ" }),
                "Circular" => json!({ "angle_deg": 360.0 }),
                "Base" | "Contour" => json!({ "params": SheetParams::default() }),
                _ => json!({}),
            };
            if ops.contains(&op) { Ok(json!({ "op": { op: fields } })) } else { Err(format!("{kind} needs an op: {}", ops.join(", "))) }
        }
        _ => return None,
    })
}

fn face(snap: &DocumentSnapshot, v: &Value) -> Result<Value, String> {
    match v.as_str().map(parse_ref).transpose()? {
        Some(GeomRef::Face { part, face }) => {
            let p = snap.parts.iter().find(|p| p.part_id == part).map(|p| &*p.mesh);
            // Not flat: its number has to do, an average normal says nothing.
            let flat = |m: &BRepSceneMesh| m.faces.iter().any(|f| f.face_id == face && matches!(f.kind, inventia_protocol::FaceSurfaceKind::Plane { .. }));
            let mut r = geometry::face_ref(&snap.parts, part, face)?;
            if !p.is_some_and(flat) {
                r.normal = [0.0; 3];
            }
            Ok(to_json(&r))
        }
        Some(_) => Err(format!("{v} is an edge, not a face \"part/face\"")),
        None => Ok(v.clone()),
    }
}

fn edge(snap: &DocumentSnapshot, v: &Value) -> Result<Value, String> {
    match v.as_str().map(parse_ref).transpose()? {
        Some(GeomRef::Edge { part, edge, local }) => geometry::edge_ref(&snap.parts, part, edge, local).map(|r| to_json(&r)),
        Some(_) => Err(format!("{v} is a face, not an edge \"part/edge/n\"")),
        None => Ok(v.clone()),
    }
}

/// "X", an edge or face reference, or a `RevolveAxis`.
fn axis(snap: &DocumentSnapshot, v: &Value) -> Result<Value, String> {
    let Some(s) = v.as_str() else { return Ok(v.clone()) };
    if matches!(s, "X" | "Y" | "Z") {
        return Ok(json!(format!("World{s}")));
    }
    if !s.contains('/') {
        return Ok(v.clone());
    }
    let part = |id| snap.parts.iter().find(|p| p.part_id == id).ok_or_else(|| format!("there is no part {id}"));
    let (o, d) = match parse_ref(s)? {
        GeomRef::Edge { part: p, edge, .. } => {
            let e = part(p)?.mesh.edges.iter().find(|e| e.edge_id == edge).ok_or_else(|| format!("there is no edge {s:?}"))?;
            let at = |p: &[f32; 3]| DVec3::from_array(p.map(f64::from));
            let (a, b) = e.points_mm.first().map(at).zip(e.points_mm.last().map(at)).ok_or("the edge has no points")?;
            if e.points_mm.iter().any(|p| (at(p) - a).cross((b - a).normalize_or_zero()).length() > 1e-3) {
                return Err(format!("{s:?} is not a straight edge"));
            }
            (a, b - a)
        }
        GeomRef::Face { part: p, face } => match part(p)?.mesh.faces.iter().find(|f| f.face_id == face).map(|f| f.kind) {
            Some(FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. }) => (axis_origin, axis_dir),
            Some(FaceSurfaceKind::Plane { origin, normal }) => (origin, normal),
            _ => return Err(format!("{s:?} is neither a round nor a flat face")),
        },
    };
    let d = d.try_normalize().ok_or("the edge has no direction")?;
    Ok(json!({ "Custom": { "origin_mm": o.to_array(), "dir": d.to_array() } }))
}

type Each<'a> = &'a dyn Fn(&DocumentSnapshot, &Value) -> Result<Value, String>;

fn each(snap: &DocumentSnapshot, v: &Value, f: Each) -> Result<Value, String> {
    v.as_array().ok_or_else(|| format!("{v} must be a list"))?.iter().map(|x| f(snap, x)).collect()
}

fn curves(snap: &DocumentSnapshot, v: &Value) -> Result<Value, String> {
    Ok(match v {
        Value::Number(id) => json!({ "sketch_id": id }),
        Value::Array(_) => json!({ "edges": each(snap, v, &edge)? }),
        Value::Object(o) => {
            let mut o = o.clone();
            if let Some(e) = o.get("edges") {
                let e = each(snap, e, &edge)?;
                o.insert("edges".into(), e);
            }
            Value::Object(o)
        }
        _ => return Err(format!("{v}: curves are a sketch id, {{\"sketch_id\", \"curve_ids\"}} or a list of edges")),
    })
}

fn section(snap: &DocumentSnapshot, v: &Value) -> Result<Value, String> {
    Ok(match v {
        Value::Number(id) => json!({ "Sketch": { "sketch_id": id } }),
        Value::String(_) => json!({ "Face": face(snap, v)? }),
        Value::Array(_) => json!({ "Edges": each(snap, v, &edge)? }),
        Value::Object(o) if o.contains_key("point") => json!({ "Point": { "sketch_id": o.get("sketch_id"), "pt_idx": o["point"] } }),
        Value::Object(o) if o.contains_key("sketch_id") => {
            let region = o.get("region").filter(|r| !r.is_null()).map(|r| json!({ "sketch_id": o["sketch_id"], "region_index": r }));
            json!({ "Sketch": { "sketch_id": o["sketch_id"], "region": region } })
        }
        _ => v.clone(),
    })
}

fn screw(name: &str) -> Result<&'static ScrewSize, String> {
    ScrewSize::find(name).ok_or_else(|| format!("unknown screw {name:?}: {}", SCREW_SIZES.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")))
}

fn hole(snap: &DocumentSnapshot, given: &Map<String, Value>, full: &mut Map<String, Value>) -> Result<(), String> {
    let num = |k: &str| given.get(k).and_then(Value::as_f64);
    let text = |k: &str| given.get(k).and_then(Value::as_str);
    if let Some(id) = given.get("sketch_id") {
        full.insert("placement".into(), json!({ "Sketch": { "sketch_id": id, "points": given.get("points").cloned().unwrap_or(json!([])) } }));
    } else if given.contains_key("plane") || given.contains_key("at_mm") {
        let plane = match given.get("plane") {
            Some(p) => plane_arg(snap, p)?,
            None => serde_json::from_value(full.get("placement").and_then(|p| p["Plane"].get("plane")).cloned().ok_or("at_mm needs a plane")?).map_err(|e| e.to_string())?,
        };
        let frame = plane.frame();
        let at = given.get("at_mm").and_then(Value::as_array).ok_or("a plane needs at_mm, the places of the holes")?;
        let at = at.iter().map(|p| match serde_json::from_value::<Vec<f64>>(p.clone()).ok().as_deref() {
            Some(&[x, y, z]) => {
                let uv = frame.to_uv(DVec3::new(x, y, z));
                Ok([uv.x, uv.y])
            }
            Some(&[x, y]) => Ok([x, y]),
            _ => Err(format!("{p} is not a place [x, y, z]")),
        });
        full.insert("placement".into(), json!({ "Plane": { "plane": plane, "at_mm": at.collect::<Result<Vec<_>, _>>()? } }));
    } else if !full.contains_key("placement") {
        return Err("a Hole needs sketch_id, or plane and at_mm".into());
    }
    let size = text("screw").map(screw).transpose()?;
    if let Some(s) = size {
        let fit: HoleFit = serde_json::from_value(json!(text("fit").unwrap_or("Normal"))).map_err(|_| "fit is Close, Normal, Loose or Tapped")?;
        full.insert("diameter_mm".into(), json!(s.diameter(fit)));
        full.insert("thread".into(), if fit == HoleFit::Tapped { json!(s.thread()) } else { Value::Null });
    } else if given.contains_key("fit") {
        return Err("fit goes with a screw, e.g. \"screw\": \"M6\"".into());
    }
    let d = num("diameter_mm").or(full.get("diameter_mm").and_then(Value::as_f64)).unwrap_or(0.0);
    if let Some(d) = num("diameter_mm") {
        full.insert("diameter_mm".into(), json!(d));
        if !given.contains_key("thread") {
            full.insert("thread".into(), Value::Null);
        }
    }
    if d <= 0.0 {
        return Err("a Hole needs a screw or a diameter_mm".into());
    }
    // Another screw needs another head size.
    let had = full.get("style").and_then(Value::as_object).and_then(|s| s.keys().next()).cloned();
    match text("head").or(had.as_deref().filter(|_| size.is_some() && !given.contains_key("style"))) {
        None => {}
        Some("Plain") => drop(full.insert("style".into(), json!("Plain"))),
        Some("Counterbore") => drop(full.insert("style".into(), json!(size.map_or(HoleStyle::Counterbore { diameter_mm: d * 1.8, depth_mm: d }, ScrewSize::counterbore)))),
        Some("Countersink") => drop(full.insert("style".into(), json!(size.map_or(HoleStyle::Countersink { diameter_mm: d * 2.0, angle_deg: 90.0 }, ScrewSize::countersink)))),
        Some(h) => return Err(format!("unknown head {h:?}: Plain, Counterbore, Countersink")),
    }
    if let Some(v) = given.get("depth_mm") {
        let tip = num("tip_angle_deg").unwrap_or(118.0);
        full.insert("depth".into(), if v.is_null() { json!("Through") } else { json!({ "Blind": { "depth_mm": v, "tip_angle_deg": tip } }) });
    }
    Ok(())
}

fn profile(v: &Value) -> Result<Value, String> {
    let Some(name) = v.as_str() else { return Ok(v.clone()) };
    let tidy = |s: &str| s.to_lowercase().replace([' ', '-'], "");
    if let Some(p) = FRAME_PROFILES.iter().find(|p| tidy(&p.label()) == tidy(name)) {
        return Ok(json!(p));
    }
    // "Square tube 35x35x2": the kind, then its sizes.
    let split = name.find(|c: char| c.is_ascii_digit()).unwrap_or(name.len());
    let sizes: Vec<f64> = name[split..].split(['x', 'X']).filter_map(|s| s.trim().parse().ok()).collect();
    let p = match (tidy(&name[..split]).as_str(), sizes.as_slice()) {
        ("squaretube", &[w, wall]) => json!({ "RectTube": { "w_mm": w, "h_mm": w, "wall_mm": wall, "radius_mm": 1.5 * wall } }),
        ("squaretube" | "recttube", &[w, h, wall]) => json!({ "RectTube": { "w_mm": w, "h_mm": h, "wall_mm": wall, "radius_mm": 1.5 * wall } }),
        ("roundtube", &[d, wall]) => json!({ "RoundTube": { "d_mm": d, "wall_mm": wall } }),
        ("angle", &[w, h, t]) => json!({ "Angle": { "w_mm": w, "h_mm": h, "t_mm": t } }),
        ("flatbar", &[w, h]) => json!({ "Flat": { "w_mm": w, "h_mm": h } }),
        ("roundbar", &[d]) => json!({ "Round": { "d_mm": d } }),
        _ => {
            let known: Vec<String> = FRAME_PROFILES.iter().map(|p| p.label()).collect();
            return Err(format!("unknown profile {name:?}. Any size of Square tube WxHxT, Rect tube WxHxT, Round tube DxT, Angle WxHxT, Flat bar WxH, Round bar D; or {}", known.join(", ")));
        }
    };
    Ok(p)
}

/// Puts the short fields in `given` into `full` and answers which keys are done.
pub fn complete(snap: &DocumentSnapshot, kind: &str, given: &Map<String, Value>, full: &mut Map<String, Value>) -> Result<Vec<String>, String> {
    let mut done: Vec<String> = Vec::new();
    match kind {
        "Hole" => {
            hole(snap, given, full)?;
            done = ["sketch_id", "points", "plane", "at_mm", "screw", "fit", "head", "depth_mm", "tip_angle_deg", "diameter_mm"].map(String::from).to_vec();
        }
        "Loft" => {
            if let Some(s) = given.get("sections") {
                full.insert("sections".into(), each(snap, s, &section)?);
                done.push("sections".into());
            }
        }
        "Frame" => {
            if let Some(p) = given.get("paths") {
                full.insert("paths".into(), each(snap, p, &curves)?);
                done.push("paths".into());
            }
            if let Some(p) = given.get("profile") {
                full.insert("profile".into(), profile(p)?);
                done.push("profile".into());
            } else if !full.contains_key("profile") {
                full.insert("profile".into(), json!(FRAME_PROFILES[4]));
            }
        }
        "Surface" | "SheetMetal" | "Body" => {
            let Some(op) = full.get_mut("op").and_then(Value::as_object_mut) else { return Ok(done) };
            let Some(now) = op.keys().next().cloned() else { return Ok(done) };
            if let Some(o) = given.get("op").filter(|o| o.as_str() != Some(&now)) {
                return Err(format!("this feature is a {now}, not {o}; delete it and make a new one"));
            }
            let Some(fields) = op[&now].as_object_mut() else { return Ok(done) };
            for (k, v) in given.iter().filter(|(k, _)| !matches!(k.as_str(), "id" | "name")) {
                done.push(k.clone());
                let value = match k.as_str() {
                    "op" => continue,
                    "curves" | "path" => curves(snap, v)?,
                    "edges" => each(snap, v, &edge)?,
                    "faces" => each(snap, v, &face)?,
                    "face" => face(snap, v)?,
                    "axis" | "axis2" => axis(snap, v)?,
                    "tool" => match v.get("part_id") {
                        Some(p) => json!({ "Part": p }),
                        None => json!({ "Plane": plane_arg(snap, v)? }),
                    },
                    "selected_regions" => {
                        let sketch = given.get("sketch_id").or(fields.get("sketch_id")).cloned();
                        each(snap, v, &|_, r| Ok(if r.is_u64() { json!({ "sketch_id": sketch, "region_index": r }) } else { r.clone() }))?
                    }
                    "thickness_mm" | "radius_mm" | "k_factor" if matches!(now.as_str(), "Base" | "Contour") => {
                        fields["params"][k] = v.clone();
                        continue;
                    }
                    _ => v.clone(),
                };
                fields.insert(k.clone(), value);
            }
            // The part is the one the open faces are on.
            if now == "Shell" && !given.contains_key("part_id")
                && let Some(p) = fields.get("faces").and_then(|f| f[0].get("part_id")).cloned()
            {
                fields.insert("part_id".into(), p);
            }
            if now == "Linear" && given.contains_key("axis2") && !fields.contains_key("count2") {
                return Err("axis2 needs spacing2_mm and count2".into());
            }
            if now == "Revolve" && !fields.contains_key("axis") {
                fields.insert("axis".into(), json!("WorldZ"));
            }
            if given.get("target_parts").and_then(Value::as_array).is_some_and(|t| !t.is_empty()) && !given.contains_key("merge_all") {
                fields.insert("merge_all".into(), json!(false));
            }
        }
        _ => {}
    }
    Ok(done)
}

/// A key the finished feature does not have, with those it takes.
pub fn unknown_field(known: &Value, given: &[String]) -> Option<(String, Vec<String>)> {
    let op = known.get("op")?.as_object()?.values().next()?.as_object()?;
    let mut takes: Vec<String> = op.keys().filter(|k| *k != "params").cloned().collect();
    if op.contains_key("params") {
        takes.extend(["thickness_mm", "radius_mm", "k_factor"].map(String::from));
    }
    let bad = given.iter().find(|k| *k != "op" && !takes.contains(k))?;
    Some((bad.clone(), takes))
}

/// Without the kernel's notes on what each reference stands for (long, and of no use outside).
pub fn without_pins(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("pin");
            o.values_mut().for_each(without_pins);
        }
        Value::Array(a) => a.iter_mut().for_each(without_pins),
        _ => {}
    }
}

/// What makes a part special: a skin, a sheet, a beam.
pub fn part_info(p: &PartBody, o: &mut Value) {
    if p.info.surface {
        o["surface"] = json!(true);
        o["area_mm2"] = json!(geometry::r(p.mass_props.surface_area_mm2));
        if let Some(o) = o.as_object_mut() {
            o.remove("volume_mm3");
        }
    }
    if let Some(s) = &p.info.sheet {
        o["sheet_thickness_mm"] = json!(geometry::r(s.thickness_mm));
    }
    if !p.info.bends.is_empty() {
        o["bends"] = p.info.bends.iter().map(|b| format!("{:.1} deg, radius {:.2}", b.angle_deg, b.radius_mm)).collect();
    }
    if let Some(b) = &p.info.beam {
        o["length_mm"] = json!(b.length_mm);
    }
}

pub fn cut_list_lines(parts: &[PartBody]) -> Vec<String> {
    cut_list(parts)
        .iter()
        .map(|r| format!("{} x {}, {:.1} mm, ends cut {:.1} / {:.1} deg, parts {:?}", r.count, r.beam.profile, r.beam.length_mm, r.beam.end_angles_deg[0], r.beam.end_angles_deg[1], r.part_ids))
        .collect()
}
