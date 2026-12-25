//! `make_drawing` and `simulate`: tabs made from a finished model. Both leave the tab they
//! started from active, so modelling goes on where it was.

use std::time::{Duration, Instant};

use inventia_math::DVec3;
use inventia_protocol::drawing::{LINE_PITCH_MM, wrap_text};
use inventia_protocol::{
    ClientRequest, DocumentSnapshot, DrawingAnnotation, DrawingAnnotationKind, DrawingSheet, DrawingView, DrawingViewDirection, DrawingViewSource,
    PartMaterial, SheetOrientation, SheetSize, SimBody, SimBodyRef, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind,
    SimulationRun, SimulationSource, SimulationStatus, StudioTabKind,
};
use serde_json::{Value, json};

use super::geometry::{GeomRef, r};
use super::measure::placement;
use super::{ToolResult, Tools, id_list, instance_part, parse_ref, str_arg};

const MARGIN_MM: f64 = 15.0;
/// Room between views, for the dimensions.
const GAP_MM: f64 = 30.0;
/// Scales people use on drawings, largest first.
const SCALES: [f64; 16] = [50.0, 20.0, 10.0, 5.0, 2.0, 1.0, 0.5, 0.2, 0.1, 0.05, 0.02, 0.01, 0.005, 0.002, 0.001, 0.0005];
/// Longest wait for a stress study before the agent is told to come back.
const STUDY_WAIT: Duration = Duration::from_secs(100);

/// Corner points of what a tab shows (only `part` when given).
fn corners(snap: &DocumentSnapshot, part: Option<u32>) -> Vec<DVec3> {
    let of = |b: inventia_math::Aabb3| {
        let (lo, hi) = (b.min.as_dvec3(), b.max.as_dvec3());
        (0..8).map(move |i| DVec3::new(if i & 1 == 0 { lo.x } else { hi.x }, if i & 2 == 0 { lo.y } else { hi.y }, if i & 4 == 0 { lo.z } else { hi.z }))
    };
    if snap.is_assembly {
        let shown = snap.assembly_instances.iter().filter(|i| i.visible);
        shown
            .filter_map(|i| Some((placement(i), instance_part(snap, i)?.mesh.bounds?)))
            .flat_map(|((rot, t), b)| of(b).map(move |p| rot * p + t))
            .collect()
    } else {
        snap.parts.iter().filter(|p| part.is_none_or(|id| p.part_id == id)).filter_map(|p| p.mesh.bounds).flat_map(of).collect()
    }
}

/// Results of a study, in a few numbers.
pub fn study_summary(snap: &DocumentSnapshot, run: &SimulationRun) -> Value {
    let status = match &run.status {
        SimulationStatus::Error { message } => return json!({ "status": "failed", "error": message }),
        SimulationStatus::Running { progress, stage } => return json!({ "status": "running", "stage": stage, "progress": r(f64::from(*progress)) }),
        SimulationStatus::Done => "done",
        SimulationStatus::Stale => "out of date: the model changed after this run",
        SimulationStatus::Meshed => "meshed, not solved",
        SimulationStatus::NotRun => "not run",
        SimulationStatus::Cancelled => "cancelled",
    };
    let mut o = json!({ "status": status });
    if let Some(res) = &run.results {
        let name = |b: SimBodyRef| match b {
            SimBodyRef::Part { part_id } => json!({ "part_id": part_id }),
            SimBodyRef::Instance { instance_id } => json!({ "instance_id": instance_id }),
        };
        o["max_von_mises_mpa"] = json!(r(res.max_von_mises_mpa));
        o["max_displacement_mm"] = json!(res.max_displacement_mm);
        o["min_safety_factor"] = json!(res.min_safety_factor.map(r));
        o["elements"] = json!(res.element_count);
        o["bodies"] = res
            .bodies
            .iter()
            .map(|b| {
                let worst = b.node_von_mises_mpa.iter().enumerate().max_by(|x, y| x.1.total_cmp(y.1)).and_then(|(i, _)| b.node_positions_mm.get(i));
                json!({ "body": name(b.body), "max_von_mises_mpa": r(b.max_von_mises_mpa), "max_displacement_mm": b.max_displacement_mm, "safety_factor": b.safety_factor.map(r), "highest_stress_at_mm": worst.map(|p| p.map(|v| r(f64::from(v)))) })
            })
            .collect();
    }
    o["problems"] = json!(snap.simulation.as_ref().map(|s| s.problems()).unwrap_or_default());
    o
}

impl Tools {
    /// Runs `f` in a new tab of `kind`, then goes back to the tab that was active. A tab whose
    /// setup fails is removed again.
    fn in_new_tab(&mut self, name: String, kind: StudioTabKind, f: impl FnOnce(&mut Self, u64) -> ToolResult) -> ToolResult {
        let before = self.current()?;
        let known: Vec<u64> = before.tabs.iter().map(|t| t.id).collect();
        let made = self.snapshot_of(&ClientRequest::CreateTab { name, kind })?;
        let tab_id = made.tabs.iter().map(|t| t.id).find(|id| !known.contains(id)).ok_or("the node did not create the tab")?;
        let out = self.snapshot_of(&ClientRequest::SelectTab { tab_id }).and_then(|_| f(self, tab_id));
        if out.is_err() {
            self.snapshot_of(&ClientRequest::DeleteTab { tab_id })?;
        }
        self.snapshot_of(&ClientRequest::SelectTab { tab_id: before.active_tab_id })?;
        out
    }

    pub(super) fn make_drawing(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let snap = self.current()?;
        let part = id_list(&json!({ "p": args.get("part_id").filter(|v| !v.is_null()).map(|v| vec![v.clone()]) }), "p")?.first().map(|p| *p as u32);
        let source = if snap.is_assembly {
            DrawingViewSource::Assembly { tab_id: snap.active_tab_id }
        } else {
            let part_id = match (part, snap.parts.as_slice()) {
                (Some(p), _) if snap.parts.iter().any(|x| x.part_id == p) => p,
                (None, [one]) => one.part_id,
                (_, []) => return Err("the active tab has no parts to draw: select a Part Studio or an Assembly first".into()),
                _ => {
                    let have: Vec<String> = snap.parts.iter().map(|p| format!("{} ({})", p.part_id, p.name)).collect();
                    return Err(format!("part_id is required, one of {}", have.join(", ")));
                }
            };
            DrawingViewSource::Part { tab_id: snap.active_tab_id, part_id }
        };
        let views: Vec<DrawingViewDirection> = match args.get("views").filter(|v| !v.is_null()) {
            None => vec![DrawingViewDirection::Front, DrawingViewDirection::Top, DrawingViewDirection::Right, DrawingViewDirection::Iso],
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| "views takes \"Front\", \"Top\", \"Right\" and \"Iso\"")?,
        };
        if views.is_empty() || (1..views.len()).any(|i| views[..i].contains(&views[i])) {
            return Err("views must name each view once".into());
        }
        let size: SheetSize = match str_arg(args, "sheet")? {
            None => SheetSize::A3,
            Some(s) => serde_json::from_value(json!(s)).map_err(|_| "sheet must be A4, A3, A2, A1 or A0")?,
        };
        let portrait = args.get("portrait").and_then(Value::as_bool).unwrap_or(false);
        let sheet = DrawingSheet { size, orientation: if portrait { SheetOrientation::Portrait } else { SheetOrientation::Landscape } };
        let points = corners(&snap, if let DrawingViewSource::Part { part_id, .. } = source { Some(part_id) } else { None });
        if points.is_empty() {
            return Err("there is nothing to draw".into());
        }
        // Third angle: Top above Front, Right beside it, Iso in the free corner.
        let cell = |d: DrawingViewDirection| match d {
            DrawingViewDirection::Front => (0, 0),
            DrawingViewDirection::Right => (1, 0),
            DrawingViewDirection::Top => (0, 1),
            DrawingViewDirection::Iso => (1, 1),
        };
        let extents: Vec<([f64; 2], [f64; 2])> = views
            .iter()
            .map(|d| {
                let (toward, up) = d.view_axes();
                let up = DVec3::from_array(up);
                let right = up.cross(DVec3::from_array(toward));
                let span = |axis: DVec3| points.iter().map(|p| p.dot(axis)).fold([f64::INFINITY, f64::NEG_INFINITY], |[a, b], v| [a.min(v), b.max(v)]);
                (span(right), span(up))
            })
            .collect();
        let (mut columns, mut rows) = ([0.0f64; 2], [0.0f64; 2]);
        for (d, (x, y)) in views.iter().zip(&extents) {
            let (c, w) = cell(*d);
            columns[c] = columns[c].max(x[1] - x[0]);
            rows[w] = rows[w].max(y[1] - y[0]);
        }
        let [width, height] = sheet.dimensions_mm();
        let notes: Vec<String> = match args.get("notes") {
            None | Some(Value::Null) => vec![],
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| "notes must be a list of texts")?,
        };
        // One block at the lower left, below the views, at most two thirds of the sheet wide.
        let notes = wrap_text(&notes.join("\n"), 0.66 * (width - 2.0 * MARGIN_MM));
        let notes_height = if notes.is_empty() { 0.0 } else { notes.lines().count() as f64 * LINE_PITCH_MM };
        let used = |s: [f64; 2]| s.iter().filter(|v| **v > 0.0).count().max(1) as f64;
        let room = |total: f64, s: [f64; 2]| (total - 2.0 * MARGIN_MM - (used(s) + 1.0) * GAP_MM) / (s[0] + s[1]).max(1e-6);
        let fits = room(width, columns).min(room(height - notes_height, rows));
        if fits <= 0.0 {
            return Err("the notes leave no room for the views: shorten them or take a larger sheet".into());
        }
        let scale = match args.get("scale").filter(|v| !v.is_null()) {
            Some(v) => v.as_f64().filter(|s| *s > 0.0).ok_or("scale must be a number above 0, e.g. 0.5 for 1:2")?,
            None => SCALES.into_iter().find(|s| *s <= fits).unwrap_or(fits.max(1e-6)),
        };
        let start = |s: [f64; 2], i: usize| MARGIN_MM + GAP_MM + if i == 1 && s[0] > 0.0 { s[0] * scale + GAP_MM } else { 0.0 };
        let name = str_arg(args, "name")?.unwrap_or("Drawing").to_string();
        self.in_new_tab(name, StudioTabKind::Drawing, |t, tab_id| {
            t.snapshot_of(&ClientRequest::SetDrawingSheet { sheet })?;
            for (d, (x, y)) in views.iter().zip(&extents) {
                let (c, w) = cell(*d);
                let position_mm = [
                    start(columns, c) + scale * (0.5 * columns[c] - 0.5 * (x[0] + x[1])),
                    notes_height + start(rows, w) + scale * (0.5 * rows[w] - 0.5 * (y[0] + y[1])),
                ];
                t.snapshot_of(&ClientRequest::UpsertDrawingView { view: DrawingView { id: 0, name: format!("{d:?}"), source, direction: *d, scale, position_mm } })?;
            }
            if !notes.is_empty() {
                let kind = DrawingAnnotationKind::Label { text: notes, position_mm: [MARGIN_MM, MARGIN_MM + notes_height - LINE_PITCH_MM], leader: None };
                t.snapshot_of(&ClientRequest::UpsertDrawingAnnotation { annotation: DrawingAnnotation { id: 0, kind } })?;
            }
            let s = t.current()?;
            let problems: Vec<&String> = s.drawing_views.iter().filter_map(|v| v.error.as_ref()).collect();
            let mut o = json!({ "drawing_tab_id": tab_id, "scale": scale, "views": views, "dimensions_shown": s.drawing_views.iter().map(|v| v.dimensions.len()).sum::<usize>(), "hint": "export with tab_id writes it as PDF or DXF." });
            if !problems.is_empty() {
                o["problems"] = json!(problems);
            }
            Ok(o)
        })
    }

    pub(super) fn simulate(&mut self, args: &Value) -> ToolResult {
        self.may_edit()?;
        let snap = self.current()?;
        let tab = snap.active_tab_id;
        let source = if snap.is_assembly { SimulationSource::Assembly { tab_id: tab } } else { SimulationSource::PartStudio { tab_id: tab } };
        let faces = |v: Option<&Value>, what: &str| -> Result<Vec<SimFaceRef>, String> {
            let list = v.and_then(Value::as_array).filter(|l| !l.is_empty()).ok_or_else(|| format!("{what} needs a list of faces"))?;
            list.iter()
                .map(|f| {
                    let (instance, at) = match f {
                        Value::Object(o) => (o.get("instance_id").and_then(Value::as_u64), o.get("at").and_then(Value::as_str)),
                        other => (None, other.as_str()),
                    };
                    let bad = || format!("{what}: {f} is not a face (\"part/face\", in an Assembly {{\"instance_id\": 1, \"at\": \"part/face\"}})");
                    let GeomRef::Face { part, face } = parse_ref(at.ok_or_else(bad)?)? else { return Err(bad()) };
                    let (body, exists) = match (snap.is_assembly, instance) {
                        (true, Some(id)) => {
                            let p = snap.assembly_instances.iter().find(|i| i.instance_id == id).and_then(|i| instance_part(&snap, i));
                            (SimBodyRef::Instance { instance_id: id }, p.is_some_and(|p| p.mesh.faces.iter().any(|x| x.face_id == face)))
                        }
                        (false, None) => (SimBodyRef::Part { part_id: part }, snap.parts.iter().any(|p| p.part_id == part && p.mesh.faces.iter().any(|x| x.face_id == face))),
                        _ => return Err(bad()),
                    };
                    if exists { Ok(SimFaceRef { body, face_id: face }) } else { Err(format!("{what}: {f} does not exist (any more)")) }
                })
                .collect()
        };
        let fixed = faces(args.get("fixed"), "fixed")?;
        let mut loads = Vec::new();
        for (i, l) in args.get("loads").and_then(Value::as_array).filter(|l| !l.is_empty()).ok_or("loads is required")?.iter().enumerate() {
            let what = format!("loads[{i}]");
            if let Some(k) = l.as_object().and_then(|o| o.keys().find(|k| !["faces", "force_n", "pressure_mpa", "gravity"].contains(&k.as_str()))) {
                return Err(format!("{what}: unknown field {k:?}"));
            }
            let kind = if l["gravity"] == true {
                SimLoadKind::standard_gravity()
            } else if let Some(f) = l.get("force_n") {
                let f = DVec3::from_array(serde_json::from_value(f.clone()).map_err(|_| format!("{what}: force_n must be [x, y, z] in N"))?);
                SimLoadKind::Force { faces: faces(l.get("faces"), &what)?, direction: SimForceDirection::Vector { dir: f.normalize_or_zero().to_array() }, magnitude_n: f.length() }
            } else if let Some(p) = l.get("pressure_mpa").and_then(Value::as_f64) {
                SimLoadKind::Pressure { faces: faces(l.get("faces"), &what)?, pressure_mpa: p }
            } else {
                return Err(format!("{what} needs force_n, pressure_mpa or gravity: true"));
            };
            loads.push(kind);
        }
        let default = match str_arg(args, "material")? {
            None => None,
            Some(m) => Some(PartMaterial::library().into_iter().find(|x| x.name.eq_ignore_ascii_case(m)).ok_or_else(|| format!("unknown material {m:?}"))?),
        };
        let wanted = id_list(args, "bodies")?;
        let all: Vec<_> = if snap.is_assembly {
            snap.assembly_instances.iter().filter(|i| i.visible).filter_map(|i| Some((i.instance_id, SimBodyRef::Instance { instance_id: i.instance_id }, instance_part(&snap, i)?))).collect()
        } else {
            snap.parts.iter().filter(|p| p.visible).map(|p| (u64::from(p.part_id), SimBodyRef::Part { part_id: p.part_id }, p)).collect()
        };
        let mut bodies = Vec::new();
        for (_, body, part) in all.into_iter().filter(|b| wanted.is_empty() || wanted.contains(&b.0)) {
            let material = part.material.clone().or(default.clone()).ok_or_else(|| format!("{} has no material: set it with set_part, or give material", part.name))?;
            bodies.push(SimBody { body, material: Some(material) });
        }
        let size = args.get("element_size_mm").and_then(Value::as_f64);
        let name = str_arg(args, "name")?.unwrap_or("Stress study").to_string();
        let assembly = snap.is_assembly;
        self.in_new_tab(name, StudioTabKind::Simulation, |t, tab_id| {
            t.snapshot_of(&ClientRequest::SetSimulationSource { source })?;
            for body in bodies {
                t.snapshot_of(&ClientRequest::UpsertSimulationBody { body })?;
            }
            t.snapshot_of(&ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: 0, name: "Fixed".into(), kind: SimFixtureKind::Fixed, faces: fixed } })?;
            for (i, kind) in loads.into_iter().enumerate() {
                t.snapshot_of(&ClientRequest::UpsertSimulationLoad { load: SimLoad { id: 0, name: format!("Load {}", i + 1), kind } })?;
            }
            if size.is_some() {
                let mut mesh = t.current()?.simulation.map(|s| s.mesh).unwrap_or_default();
                mesh.element_size_mm = size;
                t.snapshot_of(&ClientRequest::SetSimulationMesh { mesh })?;
            }
            if assembly {
                t.snapshot_of(&ClientRequest::DetectSimulationContacts { tab_id })?;
            }
            let until = Instant::now() + STUDY_WAIT;
            let mut s = t.snapshot_of(&ClientRequest::MeshSimulation { tab_id })?;
            let mut solving = false;
            loop {
                let run = s.simulation_run.clone().unwrap_or_default();
                match run.status {
                    SimulationStatus::Running { .. } if Instant::now() < until => std::thread::sleep(Duration::from_millis(150)),
                    SimulationStatus::Meshed if !solving => {
                        solving = true;
                        s = t.snapshot_of(&ClientRequest::RunSimulation)?;
                        continue;
                    }
                    _ => {
                        let mut o = study_summary(&s, &run);
                        o["study_tab_id"] = json!(tab_id);
                        if matches!(run.status, SimulationStatus::Running { .. }) {
                            o["hint"] = json!("Still running: ask get_snapshot with this tab_id for the results.");
                        }
                        return Ok(o);
                    }
                }
                s = t.current()?;
            }
        })
    }
}
