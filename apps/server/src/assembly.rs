#![forbid(unsafe_code)]

//! Assembly mates, anchored mate references and instance dragging (server side).
//!
//! - Anchored connectors (`AssemblyMateSpec::anchor_a/b`, `MateReferenceDef::anchor`) are
//!   re-resolved from the CURRENT part geometry on every rebuild of a source part, on load /
//!   merge (`load_state`), after reference fetches (`rebuild_all`) and on undo / redo of an
//!   assembly tab, by persistent face / edge id first (`recenter_on_id`); then the assembly is
//!   re-solved. Lost topology keeps the last frame and marks
//!   the mate `"Dangling: ..."`.
//! - Legacy connectors (no anchor) keep the old heuristic (`update_mate_frame_for_part_change`).
//! - `DragAssemblyInstances` is the interactive drag: transient (`commit = false`, broadcast,
//!   no undo / commit) or final (`commit = true`, one undo step + one commit).

use std::collections::HashMap;
use std::sync::Arc;

use inventia_math::assembly_solver::{
    AssemblySolveInstance, AssemblySolveReport, MATE_ACCEPT_MM, MATE_STATUS_DANGLING_PREFIX, solve_assembly, unsatisfied_mates,
    validate_assembly_mates,
};
use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind};
use inventia_math::{AssemblyMateSpec, DVec3, MateFrame};
use inventia_protocol::mate_anchor::{
    AnchorResolution, ReplicateEdgeTarget, circular_edge_anchor, circular_edge_frame_and_signature, face_frame_and_signature, face_signatures_match,
    hole_face_of_edge, infer_mate_anchor, replicate_edge_target, replicate_seed_edge, replicate_seed_face,
    resolve_mate_anchor, transfer_frame,
};
use inventia_protocol::{AssemblyInstance, EdgeId, FaceId, MateReferenceDef, PartBody, PartId, ServerResponse, StudioTabId, TreeFolder};

use crate::subassembly;
use crate::{ServerEngine, StudioTab, update_mate_frame_for_part_change};

/// `TreeFolder::kind` of the folder `ReplicateInstance` creates: it owns its instances, so
/// deleting it (`DeleteItems` / `DeleteFolder`) deletes them too, with their mates.
pub const REPLICATE_FOLDER_KIND: &str = "replicate";

const STATUS_UNSATISFIED: &str = "Unsatisfied: this mate cannot hold together with the other mates, so it is left out. Change it, or remove one of the others";
const STATUS_INVALID_PREFIX: &str = "Invalid";
const SOLVE_ITERS: usize = 40;

/// More mates than this are not left out to make the others hold.
const MAX_LEFT_OUT: usize = 6;

/// Solves the mates of `tab` with `dragged` instances pinned (soft when infeasible). When they
/// cannot all hold, those that did not hold before are left out first, then (not while something
/// is dragged) the one that fits worst, so one bad mate does not stop the others. Poses change
/// only as far as a solve succeeded. Mate statuses are refreshed (dangling statuses are kept).
pub(crate) fn solve_tab_mates_dragged(tab: &mut StudioTab, dragged: &[u64]) -> AssemblySolveReport {
    subassembly::hold_together(&mut tab.assembly_instances, dragged);
    if tab.assembly_mates.is_empty() {
        return AssemblySolveReport { accepted: true, converged: true, drag_target_reached: true, ..Default::default() };
    }
    // A subassembly is one body to the solver, under the id of its first member.
    let rigid = subassembly::groups(&tab.assembly_instances);
    let lead_of = |i: &AssemblyInstance| i.sub.as_ref().map_or(i.instance_id, |m| tab.assembly_instances[rigid[&m.group][0]].instance_id);
    let start: Vec<AssemblySolveInstance> = tab
        .assembly_instances
        .iter()
        .filter(|i| lead_of(i) == i.instance_id)
        .map(|inst| {
            let one = |i: &AssemblyInstance| (i.grounded, dragged.contains(&i.instance_id));
            let whole = inst.sub.as_ref().map(|m| {
                let pose = subassembly::group_pose(inst, m);
                let held = rigid[&m.group].iter().map(|&k| one(&tab.assembly_instances[k])).fold((false, false), |a, b| (a.0 || b.0, a.1 || b.1));
                ((pose.t.to_array(), pose.euler_deg_near(inst.rotation_deg)), held)
            });
            let ((translation_mm, rotation_deg), (grounded, dragged)) = whole.unwrap_or(((inst.translation_mm, inst.rotation_deg), one(inst)));
            AssemblySolveInstance { id: inst.instance_id, translation_mm, rotation_deg, grounded, dragged }
        })
        .collect();
    let mut inside = Vec::new();
    let mut all = tab.assembly_mates.clone();
    if !rigid.is_empty() {
        let by_id: HashMap<u64, &AssemblyInstance> = tab.assembly_instances.iter().map(|i| (i.instance_id, i)).collect();
        for m in all.iter_mut().filter(|m| !m.is_movement_relation()) {
            for (id, frame) in [(&mut m.instance_a, &mut m.connector_a), (&mut m.instance_b, &mut m.connector_b)] {
                if let Some(i) = by_id.get(id)
                    && let Some(member) = &i.sub
                {
                    (*id, *frame) = (lead_of(i), subassembly::frame_in_group(member, frame));
                }
            }
            if m.instance_a == m.instance_b {
                inside.push(m.id);
            }
        }
    }
    let solve = |left_out: &[u64]| {
        let out = |id: u64| left_out.contains(&id) || inside.contains(&id);
        let mates: Vec<AssemblyMateSpec> =
            all.iter().filter(|m| !out(m.id) && !m.movement_relation_info().is_some_and(|(_, a, b, _, _)| out(a) || out(b))).cloned().collect();
        let mut work = start.clone();
        let mut report = solve_assembly(&mut work, &mates, SOLVE_ITERS);
        let gone = all.iter().map(|m| m.id).filter(|id| !inside.contains(id) && !mates.iter().any(|m| m.id == *id));
        report.unsatisfied_mates.extend(gone);
        (work, report)
    };
    let bad_before: Vec<u64> =
        tab.assembly_mates.iter().filter(|m| m.status.as_deref().is_some_and(|s| s.starts_with("Unsatisfied"))).map(|m| m.id).collect();
    let (mut work, mut report) = solve(&[]);
    let misfits = std::mem::take(&mut report.misfits);
    if !report.accepted && !bad_before.is_empty() {
        let without = solve(&bad_before);
        if without.1.accepted {
            (work, report) = without;
        }
    }
    if !report.accepted && dragged.is_empty() {
        let mut left_out = Vec::new();
        let mut last = misfits.clone();
        while let Some((worst, _)) = last.iter().max_by(|a, b| a.1.total_cmp(&b.1)).copied()
            && left_out.len() < MAX_LEFT_OUT
        {
            left_out.push(worst);
            let without = solve(&left_out);
            if without.1.accepted {
                (work, report) = without;
                break;
            }
            last = without.1.misfits;
        }
    }
    // What did not fit together, also when leaving something out helped.
    report.misfits = misfits;
    for w in &work {
        let Some(inst) = tab.assembly_instances.iter_mut().find(|i| i.instance_id == w.id) else { continue };
        let Some(group) = inst.sub.as_ref().map(|m| m.group) else {
            inst.translation_mm = w.translation_mm;
            inst.rotation_deg = w.rotation_deg;
            continue;
        };
        let pose = Iso::new(w.translation_mm, w.rotation_deg);
        for &k in &rigid[&group] {
            let i = &mut tab.assembly_instances[k];
            if let Some(h) = i.sub.as_ref().map(subassembly::home) {
                subassembly::place(i, &pose.mul(&h));
            }
        }
    }
    for mate in &mut tab.assembly_mates {
        if mate.is_dangling() {
            continue;
        }
        mate.status = if let Some((_, why)) = report.invalid_mates.iter().find(|(id, _)| *id == mate.id) {
            Some(format!("{STATUS_INVALID_PREFIX}: {why}"))
        } else if report.unsatisfied_mates.contains(&mate.id) {
            Some(STATUS_UNSATISFIED.to_string())
        } else {
            None
        };
    }
    report
}

/// Every mate that held before (by its status) holds where the instances stand now.
fn mates_still_hold(tab: &StudioTab) -> bool {
    let one = |i: &AssemblyInstance| AssemblySolveInstance::new(i.instance_id, i.translation_mm, i.rotation_deg);
    let at: Vec<AssemblySolveInstance> = tab.assembly_instances.iter().map(one).collect();
    let held = |id: u64| tab.assembly_mates.iter().any(|m| m.id == id && !m.status.as_deref().is_some_and(|s| s.starts_with("Unsatisfied")));
    !unsatisfied_mates(&at, &tab.assembly_mates).into_iter().any(held)
}

/// Persistent ids decide. Face / edge ids survive geometry edits, so when the
/// anchor's entity still exists on `part`, the anchor's signature (reference point, radius) is
/// re-centred on it before resolving: the resolver's distance scoring then picks that entity
/// even when it moved far and another entity of the same kind now sits at its old position
/// (a moved hole passing another hole). An anchor whose id is gone is resolved unchanged.
fn recenter_on_id(part: &PartBody, anchor: &MateAnchor) -> MateAnchor {
    let mut a = anchor.clone();
    let mut set = |surface: u8, ref_point: [f64; 3], radius: f64| {
        if a.signature.surface == 0 {
            a.signature.surface = surface;
        }
        a.signature.ref_point_mm = ref_point;
        a.signature.radius_mm = radius;
    };
    match anchor.kind {
        MateAnchorKind::CircularEdgeCenter | MateAnchorKind::EdgeMidpoint | MateAnchorKind::EdgeEndpoint => {
            let edges = &part.mesh.edges;
            let Some(e) = edges
                .iter()
                .find(|e| e.edge_id == anchor.edge_id && e.local_edge_index == anchor.local_edge_index)
                .or_else(|| edges.iter().find(|e| e.edge_id == anchor.edge_id))
            else {
                return a;
            };
            if let Some((_, sig)) = circular_edge_frame_and_signature(part, e.edge_id, e.local_edge_index) {
                set(sig.surface, sig.ref_point_mm, sig.radius_mm);
            } else if anchor.kind != MateAnchorKind::CircularEdgeCenter
                && let Some(mid) = polyline_midpoint(&e.points_mm)
            {
                set(0, mid.to_array(), 0.0);
            }
        }
        _ => {
            if anchor.face_id != 0
                && let Some((_, sig)) = face_frame_and_signature(part, anchor.face_id)
            {
                set(sig.surface, sig.ref_point_mm, sig.radius_mm);
            }
        }
    }
    a
}

/// Arc-length midpoint of a polyline (the resolver's reference point of a non-circular edge).
fn polyline_midpoint(points: &[[f32; 3]]) -> Option<DVec3> {
    let pts: Vec<DVec3> = points.iter().map(|p| DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)).collect();
    let first = *pts.first()?;
    let length: f64 = pts.windows(2).map(|w| (w[1] - w[0]).length()).sum();
    let half = 0.5 * length;
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let l = (w[1] - w[0]).length();
        if acc + l >= half && l > 0.0 {
            return Some(w[0] + (w[1] - w[0]) * ((half - acc) / l));
        }
        acc += l;
    }
    Some(first)
}

/// Anchor resolution against `part` (by persistent id first, see [`recenter_on_id`]); Err =
/// dangling message.
fn resolve(part: Option<&PartBody>, anchor: &MateAnchor) -> Result<(MateFrame, MateAnchor), String> {
    match part {
        None => Err(format!("source part #{} not found", anchor.part_id)),
        Some(p) => match resolve_mate_anchor(p, &recenter_on_id(p, anchor)) {
            AnchorResolution::Resolved(f, a) => Ok((f, a)),
            AnchorResolution::Dangling(m) => Err(m),
        },
    }
}

/// Update one part-studio connector after its part was rebuilt.
pub(crate) fn update_connector_for_part_change(mc: &mut MateReferenceDef, old_part: Option<&PartBody>, new_part: &PartBody) {
    if let Some(anchor) = &mc.anchor {
        if let Ok((f, a)) = resolve(Some(new_part), anchor) {
            mc.frame = f;
            mc.anchor = Some(a);
        }
        // Dangling: keep the last frame.
    } else if let Some(old) = old_part {
        update_mate_frame_for_part_change(&mut mc.frame, old, new_part);
    }
}

impl ServerEngine {
    /// Parts the assembly evaluates for `inst` (same evaluation as the part catalog): local tab
    /// parts, or the referenced / configured evaluation (cached per refresh pass).
    fn instance_source_parts<'a>(&'a self, inst: &AssemblyInstance, cache: &'a mut HashMap<String, Arc<Vec<PartBody>>>) -> &'a [PartBody] {
        if inst.external_doc_path.is_none() && inst.config_overrides.is_empty() {
            return self.tabs.iter().find(|t| t.id == inst.source_tab_id && t.is_part_studio()).map(|t| t.parts.as_slice()).unwrap_or(&[]);
        }
        let key = format!("{:?}|{}|{:?}", inst.external_doc_path, inst.source_tab_id, inst.config_overrides);
        // Memoized across refreshes too (`eval_cache` / resolver LRU): anchor refreshes of big
        // assemblies never re-run a configured or linked Part Studio per mate.
        cache.entry(key).or_insert_with(|| {
            self.evaluate_source_parts_cached(inst.external_doc_path.as_deref(), inst.source_tab_id, &inst.config_overrides)
        })
    }

    /// Fill missing (or foreign) anchors of `mate` by inferring them from its connector frames
    /// on the instances' current part geometry.
    pub(crate) fn infer_mate_anchors(&self, assy_idx: usize, mate: &mut AssemblyMateSpec) {
        if mate.is_movement_relation() {
            mate.anchor_a = None;
            mate.anchor_b = None;
            return;
        }
        let tab = &self.tabs[assy_idx];
        let mut cache = HashMap::new();
        for side in 0..2 {
            let (inst_id, frame, anchor) = if side == 0 {
                (mate.instance_a, mate.connector_a, &mut mate.anchor_a)
            } else {
                (mate.instance_b, mate.connector_b, &mut mate.anchor_b)
            };
            let Some(inst) = tab.assembly_instances.iter().find(|i| i.instance_id == inst_id) else {
                *anchor = None;
                continue;
            };
            if anchor.as_ref().is_some_and(|a| a.part_id != inst.source_part_id) {
                *anchor = None;
            }
            if anchor.is_some() {
                continue;
            }
            let parts = self.instance_source_parts(inst, &mut cache);
            if let Some(part) = parts.iter().find(|p| p.part_id == inst.source_part_id) {
                *anchor = infer_mate_anchor(part, &frame, None);
            }
        }
    }

    /// Re-resolve anchored connectors of the mates of assembly tab `assy_idx` from current part
    /// geometry. `only_source_tab` restricts the refresh to mates touching instances of that
    /// (same-document) Part Studio. `upgrade_legacy` additionally infers anchors for legacy
    /// mates (used on load, when frames are consistent with the geometry). Returns true if any
    /// connector frame or status changed.
    pub fn refresh_assembly_anchors(&mut self, assy_idx: usize, only_source_tab: Option<StudioTabId>, upgrade_legacy: bool) -> bool {
        if assy_idx >= self.tabs.len() || !self.tabs[assy_idx].is_assembly {
            return false;
        }
        type Side = Option<Result<(MateFrame, inventia_math::assembly_solver::MateAnchor), String>>;
        let mut updates: Vec<(usize, [Side; 2], [Option<inventia_math::assembly_solver::MateAnchor>; 2])> = Vec::new();
        {
            let tab = &self.tabs[assy_idx];
            let mut cache: HashMap<String, Arc<Vec<PartBody>>> = HashMap::new();
            for (mi, mate) in tab.assembly_mates.iter().enumerate() {
                if mate.is_movement_relation() {
                    continue;
                }
                let inst_a = tab.assembly_instances.iter().find(|i| i.instance_id == mate.instance_a);
                let inst_b = tab.assembly_instances.iter().find(|i| i.instance_id == mate.instance_b);
                if let Some(src) = only_source_tab {
                    let touches = |i: Option<&AssemblyInstance>| {
                        i.is_some_and(|i| i.source_tab_id == src && i.external_doc_path.is_none())
                    };
                    if !touches(inst_a) && !touches(inst_b) {
                        continue;
                    }
                }
                let mut sides: [Side; 2] = [None, None];
                let mut inferred: [Option<inventia_math::assembly_solver::MateAnchor>; 2] = [None, None];
                for (side, (inst, anchor, frame)) in
                    [(inst_a, &mate.anchor_a, mate.connector_a), (inst_b, &mate.anchor_b, mate.connector_b)].into_iter().enumerate()
                {
                    let Some(inst) = inst else { continue };
                    let parts = self.instance_source_parts(inst, &mut cache);
                    let part = parts.iter().find(|p| p.part_id == inst.source_part_id);
                    match anchor {
                        Some(a) => {
                            sides[side] = Some(resolve(part, a).map_err(|e| {
                                if part.is_none() {
                                    format!("source part #{} of \"{}\" no longer exists", inst.source_part_id, inst.name)
                                } else {
                                    e
                                }
                            }));
                        }
                        None if upgrade_legacy => {
                            if let Some(p) = part {
                                inferred[side] = infer_mate_anchor(p, &frame, None);
                            }
                        }
                        None => {}
                    }
                }
                if sides.iter().any(Option::is_some) || inferred.iter().any(Option::is_some) {
                    updates.push((mi, sides, inferred));
                }
            }
        }
        let tab = &mut self.tabs[assy_idx];
        let mut changed = false;
        for (mi, sides, inferred) in updates {
            let mate = &mut tab.assembly_mates[mi];
            {
                let [a, b] = inferred;
                if a.is_some() {
                    mate.anchor_a = a;
                }
                if b.is_some() {
                    mate.anchor_b = b;
                }
            }
            let mut dangling = Vec::new();
            let mut checked = false;
            for (side, r) in sides.into_iter().enumerate() {
                let Some(r) = r else { continue };
                checked = true;
                match r {
                    Ok((f, a)) => {
                        let (conn, anc) = if side == 0 {
                            (&mut mate.connector_a, &mut mate.anchor_a)
                        } else {
                            (&mut mate.connector_b, &mut mate.anchor_b)
                        };
                        if *conn != f {
                            *conn = f;
                            changed = true;
                        }
                        *anc = Some(a);
                    }
                    Err(m) => dangling.push(m),
                }
            }
            if !checked {
                continue;
            }
            if dangling.is_empty() {
                if mate.is_dangling() {
                    mate.status = None;
                    changed = true;
                }
            } else {
                let s = Some(format!("{MATE_STATUS_DANGLING_PREFIX}: {} (last position kept)", dangling.join("; ")));
                if mate.status != s {
                    mate.status = s;
                    changed = true;
                }
            }
        }
        changed
    }

    /// After Part Studio `tab_idx` was rebuilt: update its own connectors and every assembly
    /// that instances its parts (anchored: re-resolve; legacy: heuristic), then re-solve.
    pub(crate) fn update_mates_after_part_rebuild(&mut self, tab_idx: usize, part_pairs: &HashMap<PartId, (PartBody, PartBody)>) {
        let tab_id = self.tabs[tab_idx].id;
        {
            let tab = &mut self.tabs[tab_idx];
            let new_parts: HashMap<PartId, PartBody> = tab.parts.iter().map(|p| (p.part_id, p.clone())).collect();
            for mc in &mut tab.mate_references {
                if let Some(new_p) = new_parts.get(&mc.part_id) {
                    let old = part_pairs.get(&mc.part_id).map(|(o, _)| o);
                    update_connector_for_part_change(mc, old, new_p);
                }
            }
            for p in &mut tab.parts {
                let part_snapshot = new_parts.get(&p.part_id);
                for mc in &mut p.mate_references {
                    if let Some(new_p) = part_snapshot {
                        let old = part_pairs.get(&mc.part_id).map(|(o, _)| o);
                        update_connector_for_part_change(mc, old, new_p);
                    }
                }
            }
        }

        let assy_idxs: Vec<usize> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.is_assembly && t.assembly_instances.iter().any(|inst| inst.source_tab_id == tab_id && inst.external_doc_path.is_none())
            })
            .map(|(i, _)| i)
            .collect();
        for ai in assy_idxs {
            // Legacy (un-anchored) connectors: heuristic from old / new part bodies.
            {
                let assy_tab = &mut self.tabs[ai];
                let inst_map: HashMap<u64, (StudioTabId, PartId, bool)> = assy_tab
                    .assembly_instances
                    .iter()
                    .map(|inst| (inst.instance_id, (inst.source_tab_id, inst.source_part_id, inst.external_doc_path.is_none())))
                    .collect();
                for mate in &mut assy_tab.assembly_mates {
                    if mate.is_movement_relation() {
                        continue;
                    }
                    if mate.anchor_a.is_none()
                        && let Some(&(src_tab, src_part, local)) = inst_map.get(&mate.instance_a)
                        && local
                        && src_tab == tab_id
                        && let Some((old_p, new_p)) = part_pairs.get(&src_part)
                    {
                        update_mate_frame_for_part_change(&mut mate.connector_a, old_p, new_p);
                    }
                    if mate.anchor_b.is_none()
                        && let Some(&(src_tab, src_part, local)) = inst_map.get(&mate.instance_b)
                        && local
                        && src_tab == tab_id
                        && let Some((old_p, new_p)) = part_pairs.get(&src_part)
                    {
                        update_mate_frame_for_part_change(&mut mate.connector_b, old_p, new_p);
                    }
                }
            }
            self.refresh_assembly_anchors(ai, Some(tab_id), false);
            solve_tab_mates_dragged(&mut self.tabs[ai], &[]);
        }
    }

    /// Re-resolve every anchored connector of assembly tab `assy_idx` and re-solve (load,
    /// merge, reference fetch, undo / redo).
    pub fn refresh_and_solve_assembly(&mut self, assy_idx: usize, upgrade_legacy: bool) {
        if assy_idx >= self.tabs.len() || !self.tabs[assy_idx].is_assembly {
            return;
        }
        self.refresh_assembly_anchors(assy_idx, None, upgrade_legacy);
        solve_tab_mates_dragged(&mut self.tabs[assy_idx], &[]);
    }

    fn assembly_tab_idx(&self, active_tab_id: StudioTabId) -> Option<usize> {
        let idx = self.tab_index(active_tab_id);
        self.tabs[idx].is_assembly.then_some(idx)
    }

    fn snapshot_resp(&self, tab_id: StudioTabId, connected_clients: u32) -> ServerResponse {
        ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients)))
    }

    /// [wire] Light drag answer: the poses of every instance of tab `idx` that differs from
    /// `before` plus every id in `always` (so a rejected / clamped request is corrected on the
    /// client). No geometry, no snapshot.
    fn poses_resp(&self, idx: usize, before: &[AssemblyInstance], always: &[u64]) -> ServerResponse {
        let tab = &self.tabs[idx];
        let before_by_id: HashMap<u64, &AssemblyInstance> = before.iter().map(|i| (i.instance_id, i)).collect();
        let poses = tab
            .assembly_instances
            .iter()
            .filter(|i| {
                always.contains(&i.instance_id)
                    || before_by_id
                        .get(&i.instance_id)
                        .is_none_or(|b| b.translation_mm != i.translation_mm || b.rotation_deg != i.rotation_deg)
            })
            .map(|i| (i.instance_id, i.translation_mm, i.rotation_deg))
            .collect();
        ServerResponse::InstancePosesUpdated { epoch: self.epoch, tab_id: tab.id, poses }
    }

    pub(crate) fn handle_upsert_assembly_instance(
        &mut self,
        active_tab_id: StudioTabId,
        instances: Vec<AssemblyInstance>,
        fixed_instance_id: Option<u64>,
        single: bool,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let Some(idx) = self.assembly_tab_idx(active_tab_id) else {
            return (ServerResponse::Error { message: "Active tab is not an Assembly tab".into() }, false);
        };
        if instances.is_empty() {
            return (self.snapshot_resp(active_tab_id, connected_clients), false);
        }
        self.epoch += 1;
        self.drag_undo_bases.remove(&active_tab_id);
        let tab = &mut self.tabs[idx];
        // [wire] Pose-only upserts (legacy per-frame drags) answer with a poses delta when the
        // client-visible undo / redo state cannot change (undo already available, nothing to
        // redo): every other field of the snapshot stays valid.
        let pose_only = !tab.undo_stack.is_empty()
            && tab.redo_stack.is_empty()
            && instances.iter().all(|req| {
                tab.assembly_instances.iter().any(|i| {
                    i.instance_id == req.instance_id
                        && AssemblyInstance { translation_mm: i.translation_mm, rotation_deg: i.rotation_deg, ..req.clone() } == *i
                })
            });
        let before: Vec<AssemblyInstance> = if pose_only { tab.assembly_instances.clone() } else { Vec::new() };
        let requested: Vec<u64> = instances.iter().map(|i| i.instance_id).collect();
        let n_requested = requested.len();
        tab.push_undo();
        let tab_name = tab.name.clone();
        let first_name = instances[0].name.clone();
        let action = upsert_action(&tab.assembly_instances, &instances);
        let mut last_id = 0;
        for inst in instances {
            last_id = tab.upsert_instance(inst, &mut self.ids);
        }
        // Moving one part of a subassembly moves all of it.
        subassembly::hold_together(&mut tab.assembly_instances, &requested);
        let dragged: Vec<u64> = if single { vec![last_id] } else { fixed_instance_id.into_iter().collect() };
        solve_tab_mates_dragged(tab, &dragged);
        let what = if n_requested > 1 { format!("{n_requested} instances") } else { first_name };
        self.record_mutation(format!("{tab_name} : {action}: {what}"));
        if pose_only {
            return (self.poses_resp(idx, &before, &requested), true);
        }
        (self.snapshot_resp(active_tab_id, connected_clients), true)
    }

    pub(crate) fn handle_drag_assembly_instances(
        &mut self,
        active_tab_id: StudioTabId,
        instances: Vec<AssemblyInstance>,
        dragged_ids: Vec<u64>,
        commit: bool,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let Some(idx) = self.assembly_tab_idx(active_tab_id) else {
            return (ServerResponse::Error { message: "Active tab is not an Assembly tab".into() }, false);
        };
        let tab_id = self.tabs[idx].id;
        if !self.drag_undo_bases.contains_key(&tab_id) {
            // Pre-drag state = the single undo step this drag will produce.
            let tab = &mut self.tabs[idx];
            tab.push_undo();
            if let Some(base) = tab.undo_stack.pop() {
                self.drag_undo_bases.insert(tab_id, base);
            }
        }
        let tab = &mut self.tabs[idx];
        let before: Vec<AssemblyInstance> = tab.assembly_instances.clone();
        let mut pinned: Vec<u64> = Vec::new();
        for req in &instances {
            if !req.translation_mm.iter().chain(req.rotation_deg.iter()).all(|v| v.is_finite()) {
                continue;
            }
            if let Some(inst) = tab.assembly_instances.iter_mut().find(|i| i.instance_id == req.instance_id) {
                inst.translation_mm = req.translation_mm;
                inst.rotation_deg = req.rotation_deg;
            }
        }
        for id in &dragged_ids {
            if tab.assembly_instances.iter().any(|i| i.instance_id == *id) && !pinned.contains(id) {
                pinned.push(*id);
            }
        }
        // A client that solved the drag itself sent poses that fit: they are taken as they are.
        // Anything else is solved around the dragged instances.
        subassembly::hold_together(&mut tab.assembly_instances, &pinned);
        if !mates_still_hold(tab) && !solve_tab_mates_dragged(tab, &pinned).accepted {
            // Keep the last accepted poses (the dragged ones included): no jumps into invalid
            // configurations while dragging.
            for inst in &mut tab.assembly_instances {
                if let Some(b) = before.iter().find(|b| b.instance_id == inst.instance_id) {
                    inst.translation_mm = b.translation_mm;
                    inst.rotation_deg = b.rotation_deg;
                }
            }
        }
        let moved = tab.assembly_instances != before;
        if commit {
            let base = self.drag_undo_bases.remove(&tab_id);
            let tab = &mut self.tabs[idx];
            let changed_since_base = base.as_ref().is_some_and(|b| b.assembly_instances != tab.assembly_instances);
            if !changed_since_base {
                return (self.snapshot_resp(active_tab_id, connected_clients), false);
            }
            if let Some(b) = base {
                tab.undo_stack.push(b);
                tab.redo_stack.clear();
            }
            self.epoch += 1;
            let tab_name = self.tabs[idx].name.clone();
            let name = self.tabs[idx]
                .assembly_instances
                .iter()
                .find(|i| pinned.first() == Some(&i.instance_id))
                .map(|i| i.name.clone())
                .unwrap_or_else(|| "Instances".into());
            self.record_mutation(format!("{tab_name} : Drag: {name}"));
            return (self.snapshot_resp(active_tab_id, connected_clients), true);
        }
        let requested: Vec<u64> = instances.iter().map(|i| i.instance_id).collect();
        if !moved {
            // Nothing changed server-side; still answer with the authoritative poses of the
            // requested instances (corrects a client that applied them optimistically).
            return (self.poses_resp(idx, &before, &requested), false);
        }
        self.epoch += 1;
        // Transient: broadcast, but no undo step and no record_mutation (the node does not
        // commit `DragAssemblyInstances { commit: false }`, see `node::is_transient`).
        // [wire] Only poses travel (tiny delta); the release (`commit = true`) answers with a
        // full snapshot as the correctness fallback.
        (self.poses_resp(idx, &before, &requested), true)
    }

    /// Close every in-progress transient drag (client gone mid-drag): a tab whose poses moved
    /// since its drag base gets exactly one undo step + one recorded mutation (the caller
    /// commits). Returns true when a mutation was recorded.
    pub fn finalize_transient_drags(&mut self) -> bool {
        if self.drag_undo_bases.is_empty() {
            return false;
        }
        let mut changed_tabs = Vec::new();
        for (tab_id, base) in std::mem::take(&mut self.drag_undo_bases) {
            let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id && t.is_assembly) else { continue };
            if base.assembly_instances != tab.assembly_instances {
                tab.undo_stack.push(base);
                tab.redo_stack.clear();
                changed_tabs.push(tab.name.clone());
            }
        }
        if changed_tabs.is_empty() {
            return false;
        }
        self.epoch += 1;
        self.record_mutation(format!("{} : Drag (completed on disconnect)", changed_tabs.join(", ")));
        true
    }

    pub(crate) fn handle_delete_assembly_instance(&mut self, active_tab_id: StudioTabId, instance_id: u64, connected_clients: u32) -> (ServerResponse, bool) {
        let Some(idx) = self.assembly_tab_idx(active_tab_id) else {
            return (ServerResponse::Error { message: "Active tab is not an Assembly tab".into() }, false);
        };
        if self.tabs[idx].assembly_instances.iter().any(|i| i.instance_id == instance_id && i.sub.is_some()) {
            let items = crate::DeleteItemsSet { instance_ids: vec![instance_id], mate_ids: vec![], feature_ids: vec![], folder_ids: vec![], connector_ids: vec![] };
            return self.handle_delete_items(active_tab_id, items, connected_clients);
        }
        self.epoch += 1;
        self.drag_undo_bases.remove(&active_tab_id);
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        tab.assembly_instances.retain(|i| i.instance_id != instance_id);
        tab.assembly_mates
            .retain(|m| m.is_movement_relation() || (m.instance_a != instance_id && m.instance_b != instance_id));
        remove_orphan_relations(&mut tab.assembly_mates);
        solve_tab_mates_dragged(tab, &[]);
        self.record_mutation(format!("{tab_name} : Delete instance #{instance_id}"));
        (self.snapshot_resp(active_tab_id, connected_clients), true)
    }

    pub(crate) fn handle_upsert_assembly_mate(&mut self, active_tab_id: StudioTabId, mut mate: AssemblyMateSpec, connected_clients: u32) -> (ServerResponse, bool) {
        let Some(idx) = self.assembly_tab_idx(active_tab_id) else {
            return (ServerResponse::Error { message: "Active tab is not an Assembly tab".into() }, false);
        };
        // Validate against the tab as it would be after the upsert.
        {
            let tab = &self.tabs[idx];
            let ids: Vec<u64> = tab.assembly_instances.iter().map(|i| i.instance_id).collect();
            let mut all: Vec<AssemblyMateSpec> = tab.assembly_mates.iter().filter(|m| m.id != mate.id || mate.id == 0).cloned().collect();
            all.push(mate.clone());
            let mine = mate.id;
            if let Some((_, why)) = validate_assembly_mates(&all, &ids).into_iter().find(|(id, _)| *id == mine) {
                return (ServerResponse::Error { message: format!("Mate \"{}\": {why}", mate.name) }, false);
            }
        }
        if !mate.is_movement_relation() {
            let group = |id: u64| self.tabs[idx].assembly_instances.iter().find(|i| i.instance_id == id).and_then(|i| i.sub.as_ref()).map(|m| m.group);
            if let (Some(a), Some(b)) = (group(mate.instance_a), group(mate.instance_b))
                && a == b
            {
                return (ServerResponse::Error { message: format!("Mate \"{}\": both parts belong to one subassembly, which moves as one; mate them in its own tab", mate.name) }, false);
            }
        }
        if mate.id == 0 {
            mate.id = self.ids.next_id();
        } else {
            self.ids.observe(mate.id);
        }
        mate.status = None;
        self.infer_mate_anchors(idx, &mut mate);
        self.drag_undo_bases.remove(&active_tab_id);
        let (mate_id, mate_name) = (mate.id, mate.name.clone());
        let bad = |tab: &StudioTab| tab.assembly_mates.iter().filter(|m| m.status.as_deref().is_some_and(|s| s.starts_with("Unsatisfied"))).map(|m| m.id).collect::<Vec<_>>();
        let tab = &mut self.tabs[idx];
        let bad_before = bad(tab);
        let before = (tab.assembly_instances.clone(), tab.assembly_mates.clone());
        if let Some(pos) = tab.assembly_mates.iter().position(|m| m.id == mate_id) {
            tab.assembly_mates[pos] = mate;
        } else {
            tab.assembly_mates.push(mate);
        }
        // Resolve the new mate's anchors against current geometry (sets the dangling status).
        self.refresh_assembly_anchors(idx, None, false);
        let report = solve_tab_mates_dragged(&mut self.tabs[idx], &[]);
        let tab = &mut self.tabs[idx];
        let broken: Vec<u64> = bad(tab).into_iter().filter(|id| *id == mate_id || !bad_before.contains(id)).collect();
        let after = (std::mem::replace(&mut tab.assembly_instances, before.0), std::mem::replace(&mut tab.assembly_mates, before.1));
        if !broken.is_empty() {
            let others: Vec<String> = after
                .1
                .iter()
                .filter(|m| m.id != mate_id && (broken.contains(&m.id) || report.misfits.iter().any(|(id, off)| *id == m.id && *off > MATE_ACCEPT_MM)))
                .take(4)
                .map(|m| format!("\"{}\"", m.name))
                .collect();
            let with = if others.is_empty() { "the parts where they are fixed".to_string() } else { others.join(", ") };
            let off = report.misfits.iter().map(|(_, off)| *off).fold(0.0, f64::max);
            let off = if off > 0.0 { format!(" (at best {off:.3} mm off)") } else { String::new() };
            return (ServerResponse::Error { message: format!("Mate \"{mate_name}\" cannot hold together with {with}{off}. Nothing was changed") }, false);
        }
        self.epoch += 1;
        tab.push_undo();
        (tab.assembly_instances, tab.assembly_mates) = after;
        let tab_name = tab.name.clone();
        self.record_mutation(format!("{tab_name} : Upsert Mate \"{mate_name}\""));
        (self.snapshot_resp(active_tab_id, connected_clients), true)
    }

    pub(crate) fn handle_delete_assembly_mate(&mut self, active_tab_id: StudioTabId, mate_id: u64, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = self.tab_index(active_tab_id);
        self.epoch += 1;
        self.drag_undo_bases.remove(&active_tab_id);
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        tab.assembly_mates.retain(|m| m.id != mate_id);
        remove_orphan_relations(&mut tab.assembly_mates);
        solve_tab_mates_dragged(tab, &[]);
        self.record_mutation(format!("{tab_name} : Delete Mate #{mate_id}"));
        (self.snapshot_resp(active_tab_id, connected_clients), true)
    }

    /// Index of assembly tab `tab_id` when `connector_id` is a connector the assembly does not
    /// own but shows from a referenced Part Studio (its part catalog). None otherwise.
    pub(crate) fn referenced_connector_assembly_idx(&self, tab_id: StudioTabId, connector_id: u64) -> Option<usize> {
        let idx = self.assembly_tab_idx(tab_id)?;
        let tab = &self.tabs[idx];
        if connector_id == 0 || tab.mate_references.iter().any(|m| m.id == connector_id) {
            return None;
        }
        self.build_part_catalog_for_tab(tab)
            .iter()
            .any(|e| e.part.mate_references.iter().any(|m| m.id == connector_id))
            .then_some(idx)
    }

    /// Hides / shows referenced connector `connector_id` in assembly tab `idx` only
    /// (`StudioTab::hidden_connectors`): one undo step, one mutation; no-op when unchanged.
    pub(crate) fn set_assembly_connector_visibility(
        &mut self,
        idx: usize,
        connector_id: u64,
        visible: bool,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let tab_id = self.tabs[idx].id;
        let pos = self.tabs[idx].hidden_connectors.binary_search(&connector_id);
        if pos.is_ok() != visible {
            return (self.snapshot_resp(tab_id, connected_clients), false);
        }
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        match pos {
            Ok(i) => {
                tab.hidden_connectors.remove(i);
            }
            Err(i) => tab.hidden_connectors.insert(i, connector_id),
        }
        let tab_name = tab.name.clone();
        let action = if visible { "Show" } else { "Hide" };
        self.record_mutation(format!("{tab_name} : {action} Mate Reference #{connector_id}"));
        (self.snapshot_resp(tab_id, connected_clients), true)
    }

    /// Part evaluated for an instance (cloned; see [`Self::instance_source_parts`]).
    fn instance_part(&self, inst: &AssemblyInstance, cache: &mut HashMap<String, Arc<Vec<PartBody>>>) -> Option<PartBody> {
        self.instance_source_parts(inst, cache).iter().find(|p| p.part_id == inst.source_part_id).cloned()
    }

    /// [replicate] `ClientRequest::ReplicateInstance` (see its docs): one undo step, one
    /// mutation, created instances grouped in a folder; a `ReplicateReport` is queued in
    /// `pending_replies` before the snapshot answer.
    pub(crate) fn handle_replicate_instance(
        &mut self,
        active_tab_id: StudioTabId,
        source_instance_id: u64,
        seed_mate_id: u64,
        target_faces: Vec<(u64, FaceId)>,
        target_edges: Vec<(u64, EdgeId, u32)>,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let err = |m: String| (ServerResponse::Error { message: format!("Replicate: {m}") }, false);
        let Some(idx) = self.assembly_tab_idx(active_tab_id) else {
            return err("the active tab is not an Assembly tab".into());
        };
        let tab = &self.tabs[idx];
        let Some(seed) = tab.assembly_mates.iter().find(|m| m.id == seed_mate_id).cloned() else {
            return err(format!("seed mate #{seed_mate_id} not found"));
        };
        if seed.is_movement_relation() {
            return err("the seed must be a mate, not a movement relation".into());
        }
        let src_side = if seed.instance_a == source_instance_id {
            0
        } else if seed.instance_b == source_instance_id {
            1
        } else {
            return err("the seed mate does not involve the source instance".into());
        };
        let Some(source) = tab.assembly_instances.iter().find(|i| i.instance_id == source_instance_id).cloned() else {
            return err("source instance not found".into());
        };
        let (tgt_inst_id, tgt_frame, tgt_anchor, src_frame, src_anchor) = if src_side == 0 {
            (seed.instance_b, seed.connector_b, seed.anchor_b.clone(), seed.connector_a, seed.anchor_a.clone())
        } else {
            (seed.instance_a, seed.connector_a, seed.anchor_a.clone(), seed.connector_b, seed.anchor_b.clone())
        };
        let Some(seed_target) = tab.assembly_instances.iter().find(|i| i.instance_id == tgt_inst_id).cloned() else {
            return err("the other instance of the seed mate no longer exists".into());
        };
        let mut cache = HashMap::new();
        let Some(seed_part) = self.instance_part(&seed_target, &mut cache) else {
            return err("the target part of the seed mate is not available".into());
        };
        // The seed's target side: a face (planes, cylinders, hole rims with a cylinder face) and /
        // or a circular edge (any rim, also of holes without a cylinder face). Face targets need
        // the face, edge targets prefer the edge.
        let seed_edge = replicate_seed_edge(&seed_part, &tgt_frame, tgt_anchor.as_ref());
        let seed_face = match (replicate_seed_face(&seed_part, &tgt_frame, tgt_anchor.as_ref()), &seed_edge) {
            (Ok(f), _) => Some(f),
            (Err(_), Some(_)) => None,
            (Err(m), None) => return err(m.into()),
        };

        let s_iso = Iso::of_instance(&source);
        let t_iso = Iso::of_instance(&seed_target);
        let c_t_inv = Iso::of_frame(&tgt_frame).inverse();

        struct Planned {
            target: u64,
            frame: inventia_math::MateFrame,
            anchor: inventia_math::assembly_solver::MateAnchor,
            translation_mm: [f64; 3],
            rotation_deg: [f64; 3],
        }
        // Same relative placement as the seed: P_new = P_T' * C_T' * C_T^-1 * P_T^-1 * P_S.
        let plan = |inst: &AssemblyInstance, frame: MateFrame, anchor| {
            let p = Iso::of_instance(inst).mul(&Iso::of_frame(&frame)).mul(&c_t_inv).mul(&t_iso.inverse()).mul(&s_iso);
            Planned {
                target: inst.instance_id,
                frame,
                anchor,
                translation_mm: p.t.to_array(),
                rotation_deg: p.euler_deg_near(source.rotation_deg),
            }
        };
        // Connector on face `fid` of `part` placed like the seed's on its face.
        let on_face = |part: &PartBody, fid: FaceId| -> Result<(MateFrame, inventia_math::assembly_solver::MateAnchor), String> {
            let (_, seed_face_frame, seed_sig) = seed_face.as_ref().ok_or("the seed is mated to a circular edge: pick circular edges")?;
            let (face_frame, sig) = face_frame_and_signature(part, fid).ok_or("face not found")?;
            if !face_signatures_match(seed_sig, &sig) {
                return Err("face differs from the seed face (type or size)".into());
            }
            let guess = transfer_frame(&tgt_frame, seed_face_frame, &face_frame);
            let anchor = infer_mate_anchor(part, &guess, Some(fid)).ok_or("could not attach a mate reference to the face")?;
            match resolve_mate_anchor(part, &anchor) {
                AnchorResolution::Resolved(f, a) => Ok((f, a)),
                AnchorResolution::Dangling(m) => Err(format!("could not attach a mate reference: {m}")),
            }
        };
        let seed_face_id = seed_face.as_ref().map(|f| f.0);
        let mut planned: Vec<Planned> = Vec::new();
        let mut skipped: Vec<(u64, FaceId, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (iid, fid) in target_faces {
            let mut skip = |why: &str| skipped.push((iid, fid, why.to_string()));
            if !seen.insert((iid, fid)) {
                skip("duplicate target");
                continue;
            }
            if iid == source_instance_id {
                skip("face of the source instance");
                continue;
            }
            if iid == tgt_inst_id && Some(fid) == seed_face_id {
                skip("already mated by the seed");
                continue;
            }
            let Some(inst) = self.tabs[idx].assembly_instances.iter().find(|i| i.instance_id == iid).cloned() else {
                skip("instance not found");
                continue;
            };
            let Some(part) = self.instance_part(&inst, &mut cache) else {
                skip("part not available");
                continue;
            };
            match on_face(&part, fid) {
                Ok((frame, anchor)) => planned.push(plan(&inst, frame, anchor)),
                Err(m) => skip(&m),
            }
        }

        // Edge targets: anchored on the circle center (`CircularEdgeCenter`), or the hole face
        // the rim stands for when the seed is on a face.
        let mut skipped_edges: Vec<(u64, EdgeId, String)> = Vec::new();
        let mut seen_edges = std::collections::HashSet::new();
        for (iid, eid, local) in target_edges {
            let mut skip = |why: &str| skipped_edges.push((iid, eid, why.to_string()));
            if !seen_edges.insert((iid, eid, local)) {
                skip("duplicate target");
                continue;
            }
            if iid == source_instance_id {
                skip("edge of the source instance");
                continue;
            }
            if iid == tgt_inst_id && seed_edge.as_ref().is_some_and(|s| s.edge_id == eid && s.local_edge_index == local) {
                skip("already mated by the seed");
                continue;
            }
            let Some(inst) = self.tabs[idx].assembly_instances.iter().find(|i| i.instance_id == iid).cloned() else {
                skip("instance not found");
                continue;
            };
            let Some(part) = self.instance_part(&inst, &mut cache) else {
                skip("part not available");
                continue;
            };
            let target = replicate_edge_target(&part, eid, local, seed_edge.as_ref().map(|s| &s.sig), seed_face.as_ref().map(|f| &f.2));
            let placed = match target {
                Err(m) => Err(m.to_string()),
                Ok(ReplicateEdgeTarget::Edge(edge_frame, _)) => {
                    // A rim whose hole face is also a picked face target: one replica only.
                    if hole_face_of_edge(&part, eid, local).is_some_and(|f| seen.contains(&(iid, f))) {
                        skip("duplicate target (its hole is also picked)");
                        continue;
                    }
                    let seed_edge_frame = seed_edge.as_ref().map(|s| s.frame).unwrap_or(edge_frame);
                    let guess = transfer_frame(&tgt_frame, &seed_edge_frame, &edge_frame);
                    match circular_edge_anchor(&part, eid, local, guess).map(|a| resolve_mate_anchor(&part, &a)) {
                        Some(AnchorResolution::Resolved(f, a)) => Ok((f, a)),
                        Some(AnchorResolution::Dangling(m)) => Err(format!("could not attach a mate reference: {m}")),
                        None => Err("not a circular edge".into()),
                    }
                }
                Ok(ReplicateEdgeTarget::HoleFace(fid)) => {
                    if iid == tgt_inst_id && Some(fid) == seed_face_id {
                        skip("already mated by the seed");
                        continue;
                    }
                    if !seen.insert((iid, fid)) {
                        skip("duplicate target (its hole is also picked)");
                        continue;
                    }
                    on_face(&part, fid)
                }
            };
            match placed {
                Ok((frame, anchor)) => planned.push(plan(&inst, frame, anchor)),
                Err(m) => skip(&m),
            }
        }

        let mut created = Vec::new();
        if !planned.is_empty() {
            self.epoch += 1;
            self.drag_undo_bases.remove(&active_tab_id);
            let tab = &mut self.tabs[idx];
            tab.push_undo();
            let tab_name = tab.name.clone();
            let n = planned.len();
            for (k, pl) in planned.into_iter().enumerate() {
                let inst = AssemblyInstance {
                    instance_id: 0,
                    translation_mm: pl.translation_mm,
                    rotation_deg: pl.rotation_deg,
                    grounded: false,
                    sub: None,
                    ..source.clone()
                };
                let new_id = tab.upsert_instance(inst, &mut self.ids);
                created.push(new_id);
                let mut mate = seed.clone();
                mate.id = self.ids.next_id();
                mate.name = format!("{} (replica {})", seed.name, k + 1);
                mate.status = None;
                if src_side == 0 {
                    mate.instance_a = new_id;
                    mate.connector_a = src_frame;
                    mate.anchor_a = src_anchor.clone();
                    mate.instance_b = pl.target;
                    mate.connector_b = pl.frame;
                    mate.anchor_b = Some(pl.anchor);
                } else {
                    mate.instance_b = new_id;
                    mate.connector_b = src_frame;
                    mate.anchor_b = src_anchor.clone();
                    mate.instance_a = pl.target;
                    mate.connector_a = pl.frame;
                    mate.anchor_a = Some(pl.anchor);
                }
                tab.assembly_mates.push(mate);
            }
            tab.folders.push(TreeFolder {
                id: self.ids.next_id(),
                name: format!("Replicate {}", source.name),
                kind: REPLICATE_FOLDER_KIND.into(),
                item_ids: created.clone(),
                collapsed: false,
            });
            self.refresh_assembly_anchors(idx, None, false);
            solve_tab_mates_dragged(&mut self.tabs[idx], &[]);
            self.record_mutation(format!("{tab_name} : Replicate \"{}\" x{n}", source.name));
        }
        let changed = !created.is_empty();
        self.pending_replies.push(ServerResponse::ReplicateReport { created_instance_ids: created, skipped, skipped_edges });
        (self.snapshot_resp(active_tab_id, connected_clients), changed)
    }

    /// Infer the topology anchor of a part-studio mate reference when the client sent none.
    pub(crate) fn infer_connector_anchor(&self, tab_idx: usize, connector: &mut MateReferenceDef) {
        if connector.anchor.as_ref().is_some_and(|a| a.part_id == connector.part_id) {
            return;
        }
        connector.anchor = self.tabs[tab_idx]
            .parts
            .iter()
            .find(|p| p.part_id == connector.part_id)
            .and_then(|p| infer_mate_anchor(p, &connector.frame, None));
    }
}

/// Drop movement relations whose referenced mates no longer exist (cascading delete).
pub(crate) fn remove_orphan_relations(mates: &mut Vec<AssemblyMateSpec>) {
    loop {
        let ids: Vec<u64> = mates.iter().filter(|m| !m.is_movement_relation()).map(|m| m.id).collect();
        let before = mates.len();
        mates.retain(|m| match m.movement_relation_info() {
            Some((_, a, b, _, _)) => ids.contains(&a) && ids.contains(&b),
            None => true,
        });
        if mates.len() == before {
            break;
        }
    }
}

/// Rigid transform (rotation + translation), `p -> r * p + t`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Iso {
    pub(crate) r: glam::DMat3,
    pub(crate) t: glam::DVec3,
}

impl Iso {
    pub(crate) fn new(translation_mm: [f64; 3], rotation_deg: [f64; 3]) -> Self {
        let [rx, ry, rz] = rotation_deg.map(f64::to_radians);
        Self { r: glam::DMat3::from_euler(glam::EulerRot::XYZ, rx, ry, rz), t: glam::DVec3::from_array(translation_mm) }
    }
    pub(crate) fn of_instance(i: &AssemblyInstance) -> Self {
        Self::new(i.translation_mm, i.rotation_deg)
    }
    pub(crate) fn at(&self, p: [f64; 3]) -> [f64; 3] {
        (self.r * glam::DVec3::from_array(p) + self.t).to_array()
    }
    pub(crate) fn turn(&self, v: [f64; 3]) -> [f64; 3] {
        (self.r * glam::DVec3::from_array(v)).to_array()
    }
    fn of_frame(f: &inventia_math::MateFrame) -> Self {
        let (x, y, z) = f.orthonormal_basis();
        Self { r: glam::DMat3::from_cols(x, y, z), t: glam::DVec3::from_array(f.origin_local_mm) }
    }
    pub(crate) fn inverse(&self) -> Self {
        let rt = self.r.transpose();
        Self { r: rt, t: -(rt * self.t) }
    }
    pub(crate) fn mul(&self, o: &Iso) -> Iso {
        Iso { r: self.r * o.r, t: self.r * o.t + self.t }
    }
    pub(crate) fn euler_deg_near(&self, prev: [f64; 3]) -> [f64; 3] {
        inventia_math::assembly_solver::quat_to_euler_deg_near(glam::DQuat::from_mat3(&self.r), prev)
    }
}

/// History label of an instance upsert, by what actually changes (not always "Drag").
fn upsert_action(existing: &[AssemblyInstance], requested: &[AssemblyInstance]) -> &'static str {
    let mut kinds: Vec<&'static str> = Vec::new();
    for r in requested {
        let k = match existing.iter().find(|i| i.instance_id == r.instance_id && r.instance_id != 0) {
            None => "Insert",
            Some(old) => {
                let pose = old.translation_mm != r.translation_mm || old.rotation_deg != r.rotation_deg;
                let same_but = |x: &AssemblyInstance| AssemblyInstance { translation_mm: old.translation_mm, rotation_deg: old.rotation_deg, ..x.clone() };
                let only_pose = same_but(r) == *old;
                if only_pose && pose {
                    if r.translation_mm == [0.0; 3] && r.rotation_deg == [0.0; 3] { "Reset position" } else { "Move" }
                } else if !pose && old.visible != r.visible && (AssemblyInstance { visible: old.visible, ..r.clone() }) == *old {
                    if r.visible { "Show" } else { "Hide" }
                } else if !pose && old.name != r.name && (AssemblyInstance { name: old.name.clone(), ..r.clone() }) == *old {
                    "Rename"
                } else if !pose && old.grounded != r.grounded && (AssemblyInstance { grounded: old.grounded, ..r.clone() }) == *old {
                    if r.grounded { "Ground" } else { "Unground" }
                } else {
                    "Edit instance"
                }
            }
        };
        if !kinds.contains(&k) {
            kinds.push(k);
        }
    }
    if kinds.len() == 1 { kinds[0] } else { "Edit instances" }
}

impl ServerEngine {
    /// World AABB of the visible instances of assembly `tab`: each instance's part
    /// bounds (part space) with the instance pose applied. `None` when nothing visible has
    /// geometry.
    pub(crate) fn assembly_world_bounds(&self, tab: &StudioTab) -> Option<inventia_math::Aabb3> {
        let mut parts_by_source: HashMap<String, Arc<Vec<PartBody>>> = HashMap::new();
        let mut out = inventia_math::Aabb3::EMPTY;
        for inst in tab.assembly_instances.iter().filter(|i| i.visible) {
            let key = format!("{:?}|{}|{:?}", inst.external_doc_path, inst.source_tab_id, inst.config_overrides);
            let parts = parts_by_source
                .entry(key)
                .or_insert_with(|| self.evaluate_source_parts_cached(inst.external_doc_path.as_deref(), inst.source_tab_id, &inst.config_overrides));
            let Some(b) = parts.iter().find(|p| p.part_id == inst.source_part_id).and_then(|p| p.mesh.bounds).filter(|b| b.is_valid()) else {
                continue;
            };
            let iso = Iso::of_instance(inst);
            for i in 0..8 {
                let c = glam::DVec3::new(
                    if i & 1 == 0 { b.min.x } else { b.max.x } as f64,
                    if i & 2 == 0 { b.min.y } else { b.max.y } as f64,
                    if i & 4 == 0 { b.min.z } else { b.max.z } as f64,
                );
                out.include((iso.r * c + iso.t).as_vec3());
            }
        }
        out.is_valid().then_some(out)
    }
}
