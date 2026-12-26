//! Evaluation of the Python scripts of custom features (script runtime v2 op-lists) into
//! OpenCASCADE solids. The Python side never touches OCCT: it emits an operation list which is
//! mapped here onto existing kernel operations (prism, revolve, boolean, transform, mirror, fillet,
//! chamfer). All script coordinates are in the feature's local frame (script XY = feature plane).

use inventia_script::runner::{self, ScriptOutput};
use inventia_script::runtime;
use inventia_math::{DVec3, PlaneFrame3};
use inventia_protocol::{ChamferMode, EdgeRef, ExtrudeMode, CustomScriptData, PartMaterial};
use serde_json::Value;

use crate::KernelError;
use crate::occt_ffi::{OcctShape, OcctWireSegC, ProfileNaming};
use crate::sketch_loops::ExactClassifiedWire;

/// Depth used for "through all" extrusions (mm).
pub const THROUGH_ALL_MM: f64 = 10_000.0;

fn err(custom: &CustomScriptData, msg: impl std::fmt::Display) -> KernelError {
    KernelError::Occt(format!("Custom script '{}': {msg}", custom.script_name))
}

/// Part metadata a script assigned to one of its bodies (`set_name`, `set_appearance`,
/// `set_material` in `inventia_py`). `None` = not set by the script.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScriptPartMeta {
    pub name: Option<String>,
    pub color_rgba: Option<[f32; 4]>,
    pub transparent: Option<bool>,
    /// Whole part material. A `meta` op sets it with `"material"`: a library material
    /// name (`PartMaterial::library_material`) or a full `PartMaterial` object; a bare
    /// `"density"` (g/cm^3) gives the material set so far (else the default) that density,
    /// renamed "Custom".
    pub material: Option<PartMaterial>,
}

impl ScriptPartMeta {
    fn merge(&mut self, op: &Value) -> Result<(), KernelError> {
        if let Some(n) = op.get("name") {
            let n = n.as_str().map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad("meta name"))?;
            self.name = Some(n.to_string());
        }
        if let Some(c) = op.get("color") {
            let a = c.as_array().filter(|a| a.len() == 4).ok_or_else(|| bad("meta color"))?;
            let mut rgba = [0.0f32; 4];
            for (dst, v) in rgba.iter_mut().zip(a) {
                let x = v.as_f64().filter(|x| (0.0..=1.0).contains(x)).ok_or_else(|| bad("meta color component"))?;
                *dst = x as f32;
            }
            self.color_rgba = Some(rgba);
        }
        if let Some(t) = op.get("transparent") {
            self.transparent = Some(t.as_bool().ok_or_else(|| bad("meta transparent"))?);
        }
        if let Some(m) = op.get("material") {
            let mat = match m {
                Value::String(name) => PartMaterial::library_material(name.trim())
                    .ok_or_else(|| KernelError::Occt(format!("unknown library material '{name}'")))?,
                Value::Object(_) => serde_json::from_value::<PartMaterial>(m.clone()).map_err(|e| KernelError::Occt(format!("bad meta material: {e}")))?,
                _ => return Err(bad("meta material")),
            };
            if let Some(problem) = mat.problem() {
                return Err(KernelError::Occt(problem));
            }
            self.material = Some(mat);
        }
        if let Some(d) = op.get("density") {
            let d = d.as_f64().filter(|d| d.is_finite() && *d > 0.0).ok_or_else(|| bad("meta density"))?;
            let base = self.material.take().unwrap_or_else(PartMaterial::aluminum_6061);
            self.material = Some(PartMaterial { name: "Custom".into(), density_g_cm3: d, ..base });
        }
        Ok(())
    }
}

/// One body produced by a script, with the metadata the script assigned to it.
#[derive(Clone)]
pub struct ScriptBody {
    pub shape: OcctShape,
    pub meta: ScriptPartMeta,
}

/// Run a runtime-v2 script and evaluate its op-list on `frame`. Anything else (not a v2 script,
/// Python missing, script error, no geometry) is an error shown on the feature.
pub fn build(custom: &CustomScriptData, frame: PlaneFrame3) -> Result<Vec<OcctShape>, KernelError> {
    Ok(build_bodies(custom, frame)?.into_iter().map(|b| b.shape).collect())
}

/// [`build`], keeping each body's script-assigned part metadata.
pub fn build_bodies(custom: &CustomScriptData, frame: PlaneFrame3) -> Result<Vec<ScriptBody>, KernelError> {
    if !runtime::is_v2_script(&custom.script_py) {
        return Err(err(custom, "not a script runtime v2 script (the script must import inventia_py)"));
    }
    let out = runner::run_script(&custom.script_py, &custom.param_values).map_err(|e| err(custom, e))?;
    let ScriptOutput::OpList { ops, .. } = &out;
    evaluate_ops_with_meta(ops, frame).map_err(|e| err(custom, e))
}

pub fn evaluate_output(out: &ScriptOutput, frame: PlaneFrame3) -> Result<Vec<OcctShape>, KernelError> {
    let ScriptOutput::OpList { ops, .. } = out;
    evaluate_ops(ops, frame)
}

// ----------------------------------------------------------------------------- frame helpers
type M3 = [[f64; 3]; 3];

struct Local {
    f: PlaneFrame3,
}

impl Local {
    fn point(&self, p: DVec3) -> DVec3 {
        self.f.origin + self.f.u_axis * p.x + self.f.v_axis * p.y + self.f.normal * p.z
    }
    fn dir(&self, d: DVec3) -> DVec3 {
        self.f.u_axis * d.x + self.f.v_axis * d.y + self.f.normal * d.z
    }
    fn basis(&self) -> M3 {
        let (u, v, n) = (self.f.u_axis, self.f.v_axis, self.f.normal);
        [[u.x, v.x, n.x], [u.y, v.y, n.y], [u.z, v.z, n.z]]
    }
    fn plane(&self, j: &Value) -> Result<PlaneFrame3, KernelError> {
        let o = vec3(&j["origin"])?;
        let n = vec3(&j["normal"])?.normalize_or_zero();
        let x = vec3(&j["x"])?.normalize_or_zero();
        if n.length_squared() < 0.5 || x.length_squared() < 0.5 {
            return Err(KernelError::Occt("degenerate plane in script output".into()));
        }
        let y = n.cross(x);
        Ok(PlaneFrame3 { origin: self.point(o), u_axis: self.dir(x), v_axis: self.dir(y), normal: self.dir(n) })
    }
    /// Local 3x4 rigid matrix -> world (R, t).
    fn matrix(&self, j: &Value) -> Result<(M3, DVec3), KernelError> {
        let rows = j.as_array().filter(|r| r.len() == 3).ok_or_else(|| bad("matrix"))?;
        let mut r = [[0.0; 3]; 3];
        let mut t = [0.0; 3];
        for i in 0..3 {
            let row = rows[i].as_array().filter(|r| r.len() == 4).ok_or_else(|| bad("matrix row"))?;
            for k in 0..3 {
                r[i][k] = row[k].as_f64().ok_or_else(|| bad("matrix value"))?;
            }
            t[i] = row[3].as_f64().ok_or_else(|| bad("matrix value"))?;
        }
        let l = self.basis();
        let lt = transpose(&l);
        let rw = mul(&mul(&l, &r), &lt);
        let o = self.f.origin;
        let lt_vec = apply(&l, DVec3::from_array(t));
        let tw = lt_vec + o - apply(&rw, o);
        Ok((rw, tw))
    }
}

fn bad(what: &str) -> KernelError {
    KernelError::Occt(format!("malformed script output: {what}"))
}

fn vec3(j: &Value) -> Result<DVec3, KernelError> {
    let a = j.as_array().ok_or_else(|| bad("vector"))?;
    let g = |i: usize| a.get(i).and_then(Value::as_f64).unwrap_or(0.0);
    if a.len() < 2 {
        return Err(bad("vector"));
    }
    Ok(DVec3::new(g(0), g(1), g(2)))
}

fn vec2(j: &Value) -> Result<[f64; 2], KernelError> {
    let a = j.as_array().filter(|a| a.len() >= 2).ok_or_else(|| bad("2D point"))?;
    Ok([a[0].as_f64().ok_or_else(|| bad("2D point"))?, a[1].as_f64().ok_or_else(|| bad("2D point"))?])
}

fn num(j: &Value, key: &str) -> f64 {
    j[key].as_f64().unwrap_or(0.0)
}

fn transpose(m: &M3) -> M3 {
    let mut o = [[0.0; 3]; 3];
    for i in 0..3 {
        for k in 0..3 {
            o[i][k] = m[k][i];
        }
    }
    o
}

fn mul(a: &M3, b: &M3) -> M3 {
    let mut o = [[0.0; 3]; 3];
    for i in 0..3 {
        for k in 0..3 {
            o[i][k] = (0..3).map(|j| a[i][j] * b[j][k]).sum();
        }
    }
    o
}

fn apply(m: &M3, v: DVec3) -> DVec3 {
    DVec3::new(
        m[0][0] * v.x + m[0][1] * v.y + m[0][2] * v.z,
        m[1][0] * v.x + m[1][1] * v.y + m[1][2] * v.z,
        m[2][0] * v.x + m[2][1] * v.y + m[2][2] * v.z,
    )
}

fn det(m: &M3) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// Euler angles (a, b, c) with R = Rz(c) * Ry(b) * Rx(a), matching `occt_transform_solid`.
pub fn euler_xyz(r: &M3) -> DVec3 {
    let sb = (-r[2][0]).clamp(-1.0, 1.0);
    let b = sb.asin();
    if b.cos().abs() > 1e-9 {
        DVec3::new(r[2][1].atan2(r[2][2]), b, r[1][0].atan2(r[0][0]))
    } else {
        DVec3::new(0.0, b, (-r[0][1]).atan2(r[1][1]))
    }
}

/// Applies a rigid world transform p' = R p + t (R may contain a reflection).
pub fn apply_rigid(shape: &OcctShape, r: &M3, t: DVec3) -> Result<OcctShape, KernelError> {
    if det(r) < 0.0 {
        // R = R' * S with S = mirror across world XY.
        let mirrored = shape.mirror(PlaneFrame3 { origin: DVec3::ZERO, u_axis: DVec3::X, v_axis: DVec3::Y, normal: DVec3::Z })?;
        let s: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, -1.0]];
        let rp = mul(r, &s);
        return mirrored.transform(t, euler_xyz(&rp));
    }
    shape.transform(t, euler_xyz(r))
}

// ----------------------------------------------------------------------------- profiles
fn seg(j: &Value) -> Result<OcctWireSegC, KernelError> {
    match j["t"].as_str() {
        Some("l") => Ok(OcctWireSegC { kind: 0, p0: vec2(&j["a"])?, pmid: [0.0, 0.0], p1: vec2(&j["b"])?, c2: [0.0; 2] }),
        Some("a") => Ok(OcctWireSegC { kind: 1, p0: vec2(&j["a"])?, pmid: vec2(&j["m"])?, p1: vec2(&j["b"])?, c2: [0.0; 2] }),
        Some("c") => Ok(OcctWireSegC { kind: 2, p0: vec2(&j["c"])?, pmid: [num(j, "r"), 0.0], p1: [0.0, 0.0], c2: [0.0; 2] }),
        _ => Err(bad("segment type")),
    }
}

fn loop_area(segs: &[OcctWireSegC]) -> f64 {
    if segs.len() == 1 && segs[0].kind == 2 {
        return if segs[0].pmid[1] > 0.5 { -1.0 } else { 1.0 };
    }
    let mut pts = Vec::new();
    for s in segs {
        pts.push(s.p0);
        if s.kind == 1 {
            pts.push(s.pmid);
        }
    }
    let n = pts.len();
    (0..n).map(|i| pts[i][0] * pts[(i + 1) % n][1] - pts[(i + 1) % n][0] * pts[i][1]).sum::<f64>() * 0.5
}

fn oriented(mut segs: Vec<OcctWireSegC>, ccw: bool) -> Vec<OcctWireSegC> {
    if segs.len() == 1 && segs[0].kind == 2 {
        segs[0].pmid[1] = if ccw { 0.0 } else { 1.0 };
        return segs;
    }
    if (loop_area(&segs) > 0.0) != ccw {
        segs.reverse();
        for s in &mut segs {
            std::mem::swap(&mut s.p0, &mut s.p1);
        }
    }
    segs
}

fn profile_wire(local: &Local, j: &Value) -> Result<(PlaneFrame3, ExactClassifiedWire), KernelError> {
    let frame = local.plane(&j["plane"])?;
    let regions = j["regions"].as_array().ok_or_else(|| bad("profile regions"))?;
    let mut wire = ExactClassifiedWire { segs: Vec::new(), wire_seg_offsets: vec![0], parent_loop: Vec::new() };
    let push = |segs: Vec<OcctWireSegC>, parent: i32, wire: &mut ExactClassifiedWire| -> i32 {
        let idx = wire.parent_loop.len() as i32;
        wire.segs.extend(segs);
        wire.wire_seg_offsets.push(wire.segs.len() as u32);
        wire.parent_loop.push(parent);
        idx
    };
    for r in regions {
        let outer: Vec<OcctWireSegC> = r["outer"].as_array().ok_or_else(|| bad("region outer"))?.iter().map(seg).collect::<Result<_, _>>()?;
        if outer.is_empty() {
            continue;
        }
        let oi = push(oriented(outer, true), -1, &mut wire);
        for h in r["holes"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let hs: Vec<OcctWireSegC> = h.as_array().ok_or_else(|| bad("region hole"))?.iter().map(seg).collect::<Result<_, _>>()?;
            if !hs.is_empty() {
                push(oriented(hs, false), oi, &mut wire);
            }
        }
    }
    if wire.is_empty() {
        return Err(KernelError::Occt("profile has no closed regions".into()));
    }
    Ok((frame, wire))
}

// ----------------------------------------------------------------------------- edge selection
fn polyline_info(pts: &[[f32; 3]]) -> (Vec<DVec3>, DVec3, f64) {
    let p: Vec<DVec3> = pts.iter().map(|q| DVec3::new(q[0] as f64, q[1] as f64, q[2] as f64)).collect();
    let len: f64 = p.windows(2).map(|w| (w[1] - w[0]).length()).sum();
    let mut acc = 0.0;
    let mut mid = p.first().copied().unwrap_or(DVec3::ZERO);
    for w in p.windows(2) {
        let l = (w[1] - w[0]).length();
        if acc + l >= len * 0.5 && l > 0.0 {
            mid = w[0] + (w[1] - w[0]) * ((len * 0.5 - acc) / l);
            break;
        }
        acc += l;
    }
    (p, mid, len)
}

fn is_straight(p: &[DVec3]) -> Option<DVec3> {
    let (a, b) = (*p.first()?, *p.last()?);
    let d = b - a;
    let l = d.length();
    if l < 1e-9 {
        return None;
    }
    let u = d / l;
    let tol = 1e-3 * l.max(1.0);
    p.iter().all(|q| (*q - a).cross(u).length() <= tol).then_some(u)
}

fn edge_matches(local: &Local, sel: &Value, p: &[DVec3]) -> Result<bool, KernelError> {
    Ok(match sel["kind"].as_str().unwrap_or("all") {
        "all" => true,
        "straight" => is_straight(p).is_some(),
        "curved" => is_straight(p).is_none(),
        "parallel" => {
            let d = local.dir(vec3(&sel["dir"])?).normalize_or_zero();
            is_straight(p).is_some_and(|u| u.cross(d).length() < 1e-3)
        }
        "in_plane" => {
            let o = local.point(vec3(&sel["origin"])?);
            let n = local.dir(vec3(&sel["normal"])?).normalize_or_zero();
            let scale = p.iter().map(|q| q.abs().max_element()).fold(1.0, f64::max);
            p.iter().all(|q| (*q - o).dot(n).abs() <= 2e-3 + 1e-6 * scale)
        }
        "and" => {
            for s in sel["items"].as_array().map(Vec::as_slice).unwrap_or_default() {
                if !edge_matches(local, s, p)? {
                    return Ok(false);
                }
            }
            true
        }
        "or" => {
            for s in sel["items"].as_array().map(Vec::as_slice).unwrap_or_default() {
                if edge_matches(local, s, p)? {
                    return Ok(true);
                }
            }
            false
        }
        "near" => {
            let tol = sel["tol"].as_f64().unwrap_or(0.5);
            let mut hit = false;
            for q in sel["points"].as_array().map(Vec::as_slice).unwrap_or_default() {
                let q = local.point(vec3(q)?);
                let d = p.windows(2).map(|w| seg_dist(q, w[0], w[1])).fold(f64::INFINITY, f64::min);
                hit |= d <= tol;
            }
            hit
        }
        other => return Err(KernelError::Occt(format!("unknown edge selector '{other}'"))),
    })
}

fn seg_dist(q: DVec3, a: DVec3, b: DVec3) -> f64 {
    let ab = b - a;
    let t = if ab.length_squared() < 1e-18 { 0.0 } else { ((q - a).dot(ab) / ab.length_squared()).clamp(0.0, 1.0) };
    (a + ab * t - q).length()
}

fn select_edges(local: &Local, shape: &OcctShape, sel: &Value) -> Result<Vec<EdgeRef>, KernelError> {
    let mesh = shape.tessellate(0.02, 0.2)?;
    let mut out = Vec::new();
    for e in &mesh.edges {
        if e.points_mm.len() < 2 {
            continue;
        }
        let (p, mid, len) = polyline_info(&e.points_mm);
        if len < 1e-6 {
            continue;
        }
        if edge_matches(local, sel, &p)? {
            out.push(EdgeRef { part_id: 0, edge_id: 0, local_edge_index: 0, midpoint_mm: mid.to_array(), pin: Default::default() });
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------------------- evaluation
struct Store {
    bodies: Vec<(String, OcctShape, ScriptPartMeta)>,
}

impl Store {
    fn idx(&self, id: &str) -> Result<usize, KernelError> {
        self.bodies.iter().position(|(b, _, _)| b == id).ok_or_else(|| KernelError::Occt(format!("script references unknown body '{id}'")))
    }
    fn get(&self, id: &str) -> Result<&OcctShape, KernelError> {
        Ok(&self.bodies[self.idx(id)?].1)
    }
    fn meta(&self, id: &str) -> Result<&ScriptPartMeta, KernelError> {
        Ok(&self.bodies[self.idx(id)?].2)
    }
    fn set(&mut self, id: &str, s: OcctShape) -> Result<(), KernelError> {
        let i = self.idx(id)?;
        self.bodies[i].1 = s;
        Ok(())
    }
    fn push(&mut self, id: String, s: OcctShape, meta: ScriptPartMeta) {
        self.bodies.push((id, s, meta));
    }
    fn remove(&mut self, id: &str) {
        self.bodies.retain(|(b, _, _)| b != id);
    }
}

fn ids(j: &Value) -> Vec<String> {
    j.as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn apply_mode(store: &mut Store, id: &str, tool: OcctShape, op: &Value) -> Result<(), KernelError> {
    match op["mode"].as_str().unwrap_or("new") {
        "new" => store.push(id.to_string(), tool, ScriptPartMeta::default()),
        mode => {
            for t in ids(&op["targets"]) {
                let cur = store.get(&t)?;
                let res = match mode {
                    "add" => cur.combine(&tool, ExtrudeMode::Add)?,
                    "remove" => cur.combine(&tool, ExtrudeMode::Remove)?,
                    "intersect" => cur.combine_op(&tool, inventia_protocol::BooleanOp::Intersect)?,
                    m => return Err(KernelError::Occt(format!("unknown mode '{m}'"))),
                };
                store.set(&t, res)?;
            }
        }
    }
    Ok(())
}

/// Persistent-naming feature id of a script op: a stable hash of its `id` string, so
/// re-running the same script names the same faces identically. 0 (unnamed) without an id.
fn op_feature_id(op: &Value) -> u64 {
    op["id"].as_str().map_or(0, |id| {
        // FNV-1a: stable across runs and platforms (unlike `DefaultHasher`).
        let h = id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
        h.max(1)
    })
}

/// Script profiles have no sketch entity ids: segments are tagged by their (deterministic)
/// position in the profile.
fn index_tags(wire: &ExactClassifiedWire) -> Vec<u64> {
    (1..=wire.segs.len() as u64).collect()
}

pub fn evaluate_ops(ops: &[Value], frame: PlaneFrame3) -> Result<Vec<OcctShape>, KernelError> {
    Ok(evaluate_ops_with_meta(ops, frame)?.into_iter().map(|b| b.shape).collect())
}

/// Evaluates an op-list, returning the surviving bodies in creation order with their metadata.
/// Pattern copies inherit their source body's metadata; a union keeps the target's.
pub fn evaluate_ops_with_meta(ops: &[Value], frame: PlaneFrame3) -> Result<Vec<ScriptBody>, KernelError> {
    let local = Local { f: frame };
    let mut store = Store { bodies: Vec::new() };
    for (n, op) in ops.iter().enumerate() {
        let kind = op["op"].as_str().unwrap_or("?");
        let ctx = |e: KernelError| KernelError::Occt(format!("op #{} ({kind}): {e}", n + 1));
        (|| -> Result<(), KernelError> {
            match kind {
                "extrude" => {
                    let (pf, wire) = profile_wire(&local, &op["profile"])?;
                    let (d1, d2) = (num(op, "depth"), num(op, "depth2"));
                    let (mut lo, mut hi) = (-d2, d1);
                    if op["symmetric"].as_bool().unwrap_or(false) {
                        let total = if op["through_all"].as_bool().unwrap_or(false) { 2.0 * THROUGH_ALL_MM } else { (d1 + d2).abs() };
                        (lo, hi) = (-total / 2.0, total / 2.0);
                    } else if op["through_all"].as_bool().unwrap_or(false) {
                        if d1 == 0.0 && d2 > 0.0 {
                            lo = -THROUGH_ALL_MM;
                        } else {
                            hi = THROUGH_ALL_MM;
                        }
                    }
                    if hi < lo {
                        std::mem::swap(&mut lo, &mut hi);
                    }
                    if hi - lo < 1e-9 {
                        return Err(KernelError::Occt("extrude depth is zero".into()));
                    }
                    let shifted = PlaneFrame3 { origin: pf.origin + pf.normal * lo, ..pf };
                    let tags = index_tags(&wire);
                    let naming = ProfileNaming { feature_id: op_feature_id(op), seg_tags: &tags };
                    let tool = OcctShape::extrude_wire_named(shifted, &wire, hi - lo, false, naming)?;
                    apply_mode(&mut store, op["id"].as_str().unwrap_or("extrude"), tool, op)
                }
                "revolve" => {
                    let (pf, wire) = profile_wire(&local, &op["profile"])?;
                    let ao = local.point(vec3(&op["axis_origin"])?);
                    let ad = local.dir(vec3(&op["axis_dir"])?).normalize_or_zero();
                    let angle = num(op, "angle");
                    let tags = index_tags(&wire);
                    let naming = ProfileNaming { feature_id: op_feature_id(op), seg_tags: &tags };
                    let mut tool = OcctShape::revolve_wire_named(pf, &wire, ao, ad, angle, op["symmetric"].as_bool().unwrap_or(false), naming)?;
                    let start = num(op, "start_angle");
                    if start.abs() > 1e-12 {
                        let (r, t) = rotation_about(ao, ad, start);
                        tool = apply_rigid(&tool, &r, t)?;
                    }
                    apply_mode(&mut store, op["id"].as_str().unwrap_or("revolve"), tool, op)
                }
                "boolean" => {
                    let targets = ids(&op["targets"]);
                    let tools = ids(&op["tools"]);
                    match op["kind"].as_str().unwrap_or("") {
                        "union" => {
                            let t = targets.first().ok_or_else(|| bad("union target"))?;
                            let mut acc = store.get(t)?.clone();
                            for tl in &tools {
                                acc = acc.combine(store.get(tl)?, ExtrudeMode::Add)?;
                            }
                            store.set(t, acc)?;
                            for tl in &tools {
                                store.remove(tl);
                            }
                        }
                        "subtract" | "intersect" => {
                            let subtract = op["kind"] == "subtract";
                            let mut tool_shape: Option<OcctShape> = None;
                            for tl in &tools {
                                let s = store.get(tl)?.clone();
                                tool_shape = Some(match tool_shape {
                                    None => s,
                                    Some(a) => a.combine(&s, ExtrudeMode::Add)?,
                                });
                            }
                            let tool = tool_shape.ok_or_else(|| bad("boolean tools"))?;
                            for t in &targets {
                                let cur = store.get(t)?;
                                let res = if subtract {
                                    cur.combine(&tool, ExtrudeMode::Remove)?
                                } else {
                                    cur.combine_op(&tool, inventia_protocol::BooleanOp::Intersect)?
                                };
                                store.set(t, res)?;
                            }
                            if !op["keep_tools"].as_bool().unwrap_or(false) {
                                for tl in &tools {
                                    store.remove(tl);
                                }
                            }
                        }
                        k => return Err(KernelError::Occt(format!("unknown boolean kind '{k}'"))),
                    }
                    Ok(())
                }
                "transform" => {
                    let (r, t) = local.matrix(&op["matrix"])?;
                    for b in ids(&op["bodies"]) {
                        let s = apply_rigid(store.get(&b)?, &r, t)?;
                        store.set(&b, s)?;
                    }
                    Ok(())
                }
                "pattern" => {
                    let src = ids(&op["bodies"]);
                    let merge = op["merge"].as_bool().unwrap_or(false);
                    let transforms = op["transforms"].as_array().ok_or_else(|| bad("pattern transforms"))?;
                    let new_ids = op["ids"].as_array().cloned().unwrap_or_default();
                    for (k, m) in transforms.iter().enumerate() {
                        let (r, t) = local.matrix(m)?;
                        let row = new_ids.get(k).map(ids).unwrap_or_default();
                        for (j, b) in src.iter().enumerate() {
                            let copy = apply_rigid(store.get(b)?, &r, t)?;
                            if merge {
                                let fused = store.get(b)?.combine(&copy, ExtrudeMode::Add)?;
                                store.set(b, fused)?;
                            } else {
                                let nid = row.get(j).cloned().unwrap_or_else(|| format!("{b}#{k}"));
                                let meta = store.meta(b)?.clone();
                                store.push(nid, copy, meta);
                            }
                        }
                    }
                    Ok(())
                }
                "mirror" => {
                    let pf = local.plane(&op["plane"])?;
                    for b in ids(&op["bodies"]) {
                        let m = store.get(&b)?.mirror(pf)?;
                        let fused = store.get(&b)?.combine(&m, ExtrudeMode::Add)?;
                        store.set(&b, fused)?;
                    }
                    Ok(())
                }
                "fillet" | "chamfer" => {
                    for b in ids(&op["bodies"]) {
                        let shape = store.get(&b)?;
                        let edges = select_edges(&local, shape, &op["edges"])?;
                        if edges.is_empty() {
                            return Err(KernelError::Occt(format!("no edges of body '{b}' matched the {kind} selection")));
                        }
                        let (res, skipped) = if kind == "fillet" {
                            shape.fillet_edges(&edges, num(op, "radius"), op_feature_id(op))?
                        } else {
                            let (d1, d2) = (num(op, "distance"), num(op, "distance2"));
                            let mode = if (d1 - d2).abs() < 1e-12 { ChamferMode::EqualDistance } else { ChamferMode::TwoDistances };
                            shape.chamfer_edges(&edges, mode, d1, d2, false, op_feature_id(op))?
                        };
                        if let Some(e) = skipped {
                            return Err(e);
                        }
                        store.set(&b, res)?;
                    }
                    Ok(())
                }
                "delete" => {
                    for b in ids(&op["bodies"]) {
                        store.remove(&b);
                    }
                    Ok(())
                }
                "meta" => {
                    let b = op["body"].as_str().ok_or_else(|| bad("meta body"))?;
                    let i = store.idx(b)?;
                    store.bodies[i].2.merge(op)
                }
                other => Err(KernelError::Occt(format!("unsupported op '{other}'"))),
            }
        })()
        .map_err(ctx)?;
    }
    if store.bodies.is_empty() {
        return Err(KernelError::Occt("script produced no bodies".into()));
    }
    Ok(store.bodies.into_iter().map(|(_, shape, meta)| ScriptBody { shape, meta }).collect())
}

fn rotation_about(o: DVec3, k: DVec3, angle: f64) -> (M3, DVec3) {
    let (c, s) = (angle.cos(), angle.sin());
    let cc = 1.0 - c;
    let (x, y, z) = (k.x, k.y, k.z);
    let r = [
        [c + x * x * cc, x * y * cc - z * s, x * z * cc + y * s],
        [y * x * cc + z * s, c + y * y * cc, y * z * cc - x * s],
        [z * x * cc - y * s, z * y * cc + x * s, c + z * z * cc],
    ];
    let t = o - apply(&r, o);
    (r, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rz(c: f64) -> M3 {
        [[c.cos(), -c.sin(), 0.0], [c.sin(), c.cos(), 0.0], [0.0, 0.0, 1.0]]
    }
    fn ry(b: f64) -> M3 {
        [[b.cos(), 0.0, b.sin()], [0.0, 1.0, 0.0], [-b.sin(), 0.0, b.cos()]]
    }
    fn rx(a: f64) -> M3 {
        [[1.0, 0.0, 0.0], [0.0, a.cos(), -a.sin()], [0.0, a.sin(), a.cos()]]
    }

    #[test]
    fn euler_roundtrip() {
        for (a, b, c) in [(0.3, -0.7, 2.1), (0.0, std::f64::consts::FRAC_PI_2, 0.4), (-2.0, 0.2, -3.0)] {
            let r = mul(&mul(&rz(c), &ry(b)), &rx(a));
            let e = euler_xyz(&r);
            let r2 = mul(&mul(&rz(e.z), &ry(e.y)), &rx(e.x));
            for i in 0..3 {
                for k in 0..3 {
                    assert!((r[i][k] - r2[i][k]).abs() < 1e-9, "{r:?} vs {r2:?}");
                }
            }
        }
    }
}
