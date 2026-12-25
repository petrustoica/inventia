#![forbid(unsafe_code)]
//! Assembly Replicate: the dialog collects a seed mate, its source instance and typed targets
//! (faces as [`FaceKey`] and circular edges as [`EdgeTarget`], owned by an instance); the node
//! does the work (`ClientRequest::ReplicateInstance`, one undo step) and answers with
//! `ReplicateReport`.
//!
//! The client pre-filters targets with the SAME rules as the node
//! (`mate_anchor::replicate_seed_face` / `replicate_seed_edge` + `replicate_target_matches` /
//! `replicate_edge_target`), so hover only lights targets the node will accept and the dialog
//! count matches what gets created.
//!
//! A clicked circular EDGE (a hole rim) is sent as an edge target: with a seed on a
//! circular edge it matches rims of the same radius, also of holes without a cylinder face;
//! with a seed on a face the node places it on the hole face it stands for.

use std::collections::HashMap;

use egui::{Color32, RichText};
use inventia_math::AssemblyMateSpec;
use inventia_math::assembly_solver::MateAnchorSignature;
use inventia_protocol::mate_anchor::{
    ReplicateEdgeTarget, ReplicateSeedEdge, circular_edge_frame_and_signature, hole_face_of_edge, replicate_edge_target,
    replicate_seed_edge, replicate_seed_face, replicate_target_matches,
};
use inventia_protocol::{ClientRequest, EdgeId, EdgeRef, FaceId};

use crate::rpc_client::RpcClientHandle;
use crate::selection::{ClickMode, FaceKey, GeomOwner, click};
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;

/// Target side of the seed mate (what replicas are mated onto): its face and / or its
/// circular edge.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ReplicateSeed {
    pub target_instance: u64,
    /// The seed face; `0` (with a default `sig`) when the seed is on a circular edge that has no
    /// face to stand for (a bare rim): face targets are then refused.
    pub seed_face: FaceId,
    pub sig: MateAnchorSignature,
    /// The seed's circular edge, when it is mated to one.
    pub edge: Option<ReplicateSeedEdge>,
}

/// A picked circular edge target: `(instance, edge id, local edge index)`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgeTarget {
    pub instance_id: u64,
    pub edge_id: EdgeId,
    pub local_edge_index: u32,
}

impl EdgeTarget {
    pub fn new(instance_id: u64, edge: &EdgeRef) -> Self {
        Self { instance_id, edge_id: edge.edge_id, local_edge_index: edge.local_edge_index }
    }
}

/// `(source instance, seed mate, snapshot epoch)`.
type SeedCacheKey = (u64, u64, u64);

#[derive(Clone, Debug, Default)]
pub struct ReplicateDialogState {
    pub source_instance_id: Option<u64>,
    pub seed_mate_id: Option<u64>,
    /// Picked target faces (click toggles), in pick order.
    pub targets: Vec<FaceKey>,
    /// Picked circular edge targets (click toggles), in pick order.
    pub edge_targets: Vec<EdgeTarget>,
    /// `(source, mate, snapshot epoch)` -> resolved seed.
    seed_cache: Option<(SeedCacheKey, Result<ReplicateSeed, String>)>,
    /// Signature match per face for the cached seed.
    match_cache: HashMap<FaceKey, bool>,
    /// Edge target check per edge for the cached seed (`Err` = skip reason).
    edge_cache: HashMap<EdgeTarget, Result<(), String>>,
}

/// Last node report, shown until dismissed.
#[derive(Clone, Debug, Default)]
pub struct ReplicateReportView {
    pub created: usize,
    /// `(instance_id, face_id, reason)`.
    pub skipped: Vec<(u64, FaceId, String)>,
    /// `(instance_id, edge_id, reason)`.
    pub skipped_edges: Vec<(u64, EdgeId, String)>,
}

/// Mates usable as a replicate seed (movement relations are not).
pub fn seed_mates(mates: &[AssemblyMateSpec], instance: Option<u64>) -> impl Iterator<Item = &AssemblyMateSpec> {
    mates
        .iter()
        .filter(move |m| !m.is_movement_relation() && instance.is_none_or(|i| m.instance_a == i || m.instance_b == i))
}

/// Why the node would skip `key` (same rules and order as the node handler), `None` if it is a
/// valid target. `sig_matches` is only evaluated when the cheap checks pass.
pub fn target_skip_reason(
    seed: &ReplicateSeed,
    source: u64,
    key: FaceKey,
    sig_matches: impl FnOnce() -> bool,
) -> Option<&'static str> {
    let GeomOwner::Instance(iid) = key.owner else { return Some("not an assembly face") };
    if iid == source {
        return Some("face of the source instance");
    }
    if iid == seed.target_instance && key.face_id == seed.seed_face {
        return Some("already mated by the seed");
    }
    if seed.seed_face == 0 {
        return Some("the seed is mated to a circular edge: pick circular edges");
    }
    if !sig_matches() {
        return Some("face differs from the seed face (type or size)");
    }
    None
}

impl ReplicateDialogState {
    /// Dialog pre-filled from the selection: a selected mate is the seed (source = the
    /// selected instance if it is on the mate, else side A); a selected instance with exactly
    /// one seed mate implies that mate.
    pub fn from_selection(ui: &ClientUiState) -> Self {
        let mates = &ui.snapshot.assembly_mates;
        let sel_inst = ui.selected_instance_set().last().copied();
        let mut st = Self::default();
        if let Some(m) = ui.selected_mate_ids.iter().rev().find_map(|id| seed_mates(mates, None).find(|m| m.id == *id)) {
            st.seed_mate_id = Some(m.id);
            st.source_instance_id = Some(match sel_inst {
                Some(i) if i == m.instance_b => m.instance_b,
                _ => m.instance_a,
            });
        } else if let Some(inst) = sel_inst {
            st.source_instance_id = Some(inst);
            let mut it = seed_mates(mates, Some(inst));
            if let (Some(m), None) = (it.next(), it.next()) {
                st.seed_mate_id = Some(m.id);
            }
        }
        st
    }

    /// Picks `m` as the seed mate (a click on the mate in the tree): the source stays when it
    /// is on the mate, else side A; picked targets are dropped.
    pub fn set_seed_mate(&mut self, m: &AssemblyMateSpec) {
        self.seed_mate_id = Some(m.id);
        if !self.source_instance_id.is_some_and(|s| s == m.instance_a || s == m.instance_b) {
            self.source_instance_id = Some(m.instance_a);
        }
        self.clear_targets();
    }

    /// Drops every picked face and edge target.
    pub fn clear_targets(&mut self) {
        self.targets.clear();
        self.edge_targets.clear();
    }

    /// Resolved seed for the current source / mate (cached per snapshot epoch).
    pub fn seed(&mut self, ui: &ClientUiState) -> Result<ReplicateSeed, String> {
        let (Some(source), Some(mate_id)) = (self.source_instance_id, self.seed_mate_id) else {
            return Err("Pick a seed mate".into());
        };
        let key = (source, mate_id, ui.snapshot.epoch);
        if self.seed_cache.as_ref().is_none_or(|(k, _)| *k != key) {
            self.match_cache.clear();
            self.edge_cache.clear();
            self.seed_cache = Some((key, resolve_seed(ui, source, mate_id)));
        }
        self.seed_cache.as_ref().map(|(_, r)| r.clone()).unwrap_or_else(|| Err("Pick a seed mate".into()))
    }

    /// `None` if `key` is a valid target for the current seed, else the reason.
    pub fn skip_reason(&mut self, ui: &ClientUiState, key: FaceKey) -> Option<String> {
        let seed = match self.seed(ui) {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        let source = self.source_instance_id.unwrap_or(0);
        let cache = &mut self.match_cache;
        target_skip_reason(&seed, source, key, || {
            *cache.entry(key).or_insert_with(|| {
                ui.owner_part(key.owner).is_some_and(|p| replicate_target_matches(p, key.face_id, &seed.sig))
            })
        })
        .map(str::to_string)
    }

    /// `None` if circular edge target `t` is valid for the current seed, else the reason
    /// (same rules and order as the node handler).
    pub fn edge_skip_reason(&mut self, ui: &ClientUiState, t: EdgeTarget) -> Option<String> {
        let seed = match self.seed(ui) {
            Ok(s) => s,
            Err(e) => return Some(e),
        };
        if self.source_instance_id == Some(t.instance_id) {
            return Some("edge of the source instance".into());
        }
        if t.instance_id == seed.target_instance
            && seed.edge.is_some_and(|e| e.edge_id == t.edge_id && e.local_edge_index == t.local_edge_index)
        {
            return Some("already mated by the seed".into());
        }
        let res = self.edge_cache.entry(t).or_insert_with(|| {
            let part = ui.owner_part(GeomOwner::Instance(t.instance_id)).ok_or("part not available")?;
            let seed_face_sig = (seed.seed_face != 0).then_some(&seed.sig);
            match replicate_edge_target(part, t.edge_id, t.local_edge_index, seed.edge.as_ref().map(|e| &e.sig), seed_face_sig)? {
                ReplicateEdgeTarget::HoleFace(fid) if t.instance_id == seed.target_instance && fid == seed.seed_face => {
                    Err("already mated by the seed")
                }
                _ => Ok(()),
            }
            .map_err(str::to_string)
        });
        res.clone().err()
    }

    /// Picked edge targets the node will accept (deduplicated, pick order).
    pub fn valid_edge_targets(&mut self, ui: &ClientUiState) -> Vec<EdgeTarget> {
        let mut out: Vec<EdgeTarget> = Vec::new();
        for t in self.edge_targets.clone() {
            if !out.contains(&t) && self.edge_skip_reason(ui, t).is_none() {
                out.push(t);
            }
        }
        out
    }

    /// Picked targets the node will accept (deduplicated, pick order).
    pub fn valid_targets(&mut self, ui: &ClientUiState) -> Vec<FaceKey> {
        let mut out: Vec<FaceKey> = Vec::new();
        for k in self.targets.clone() {
            if !out.contains(&k) && self.skip_reason(ui, k).is_none() {
                out.push(k);
            }
        }
        out
    }

    /// The one request the OK button sends.
    pub fn request(&mut self, ui: &ClientUiState) -> Option<ClientRequest> {
        let (source, mate) = (self.source_instance_id?, self.seed_mate_id?);
        let targets = self.valid_targets(ui);
        let edges = self.valid_edge_targets(ui);
        if targets.is_empty() && edges.is_empty() {
            return None;
        }
        Some(ClientRequest::ReplicateInstance {
            source_instance_id: source,
            seed_mate_id: mate,
            target_faces: targets.iter().filter_map(|k| Some((k.owner.instance_id()?, k.face_id))).collect(),
            target_edges: edges.iter().map(|t| (t.instance_id, t.edge_id, t.local_edge_index)).collect(),
        })
    }

    /// Forgets the resolved seed and match results (meshes changed without a new epoch, e.g.
    /// stub meshes patched in by `ServerResponse::Meshes`).
    pub fn invalidate_caches(&mut self) {
        self.seed_cache = None;
        self.match_cache.clear();
        self.edge_cache.clear();
    }

    /// Drops references to instances / mates the snapshot no longer has.
    pub fn prune(&mut self, ui: &ClientUiState) {
        let snap = &ui.snapshot;
        let inst_ok = |id: u64| snap.assembly_instances.iter().any(|i| i.instance_id == id);
        self.targets.retain(|k| k.owner.instance_id().is_some_and(inst_ok));
        self.edge_targets.retain(|t| inst_ok(t.instance_id));
        if self.seed_mate_id.is_some_and(|id| !snap.assembly_mates.iter().any(|m| m.id == id)) {
            self.seed_mate_id = None;
        }
        if self.source_instance_id.is_some_and(|id| !inst_ok(id)) {
            self.source_instance_id = None;
        }
    }
}

/// Seed target face of mate `mate_id` seen from `source` (mirrors the node handler).
pub fn resolve_seed(ui: &ClientUiState, source: u64, mate_id: u64) -> Result<ReplicateSeed, String> {
    let m = ui.snapshot.assembly_mates.iter().find(|m| m.id == mate_id).ok_or("Seed mate not found")?;
    if m.is_movement_relation() {
        return Err("The seed must be a mate, not a movement relation".into());
    }
    let (tgt, frame, anchor) = if m.instance_a == source {
        (m.instance_b, m.connector_b, m.anchor_b.as_ref())
    } else if m.instance_b == source {
        (m.instance_a, m.connector_a, m.anchor_a.as_ref())
    } else {
        return Err("The seed mate does not involve the source instance".into());
    };
    let part = ui.owner_part(GeomOwner::Instance(tgt)).ok_or("The target part of the seed mate is not available")?;
    let edge = replicate_seed_edge(part, &frame, anchor);
    let (seed_face, sig) = match (replicate_seed_face(part, &frame, anchor), edge) {
        (Ok((fid, _, sig)), _) => (fid, sig),
        (Err(_), Some(_)) => (0, MateAnchorSignature::default()),
        (Err(e), None) => {
            let mut s = e.to_string();
            if let Some(c) = s.get_mut(0..1) {
                c.make_ascii_uppercase();
            }
            return Err(s);
        }
    };
    Ok(ReplicateSeed { target_instance: tgt, seed_face, sig, edge })
}

/// The hole (cylinder face) a circular edge of instance `instance_id` stands for (lit while the
/// rim is hovered). `None` for any other edge, or a rim without a cylinder face.
pub fn hole_face_for_edge(ui: &ClientUiState, instance_id: u64, edge: &EdgeRef) -> Option<FaceKey> {
    let part = ui.owner_part(GeomOwner::Instance(instance_id))?;
    hole_face_of_edge(part, edge.edge_id, edge.local_edge_index).map(|fid| FaceKey::instance(instance_id, fid))
}

/// `true` when `edge` of instance `instance_id` is a circular edge (a possible edge target).
pub fn is_circular_edge(ui: &ClientUiState, instance_id: u64, edge: &EdgeRef) -> bool {
    ui.owner_part(GeomOwner::Instance(instance_id))
        .is_some_and(|p| circular_edge_frame_and_signature(p, edge.edge_id, edge.local_edge_index).is_some())
}

/// Hover filter for a circular EDGE of instance `instance_id`: `true` when the node would
/// accept it as an edge target of the current seed.
pub fn hover_edge_allowed(ui: &mut ClientUiState, instance_id: u64, edge: &EdgeRef) -> bool {
    let Some(mut dlg) = ui.assembly_replicate_dialog.take() else { return true };
    let ok = dlg.edge_skip_reason(ui, EdgeTarget::new(instance_id, edge)).is_none();
    ui.assembly_replicate_dialog = Some(dlg);
    ok
}

/// Viewport click on a circular EDGE while the dialog is open: toggles it as an edge target
/// (removing is always allowed; a rim that does not match the seed is refused with a banner).
/// Returns `false` when the edge is not circular, so the caller can fall back to the face under
/// the cursor.
pub fn click_edge_target(ui: &mut ClientUiState, instance_id: u64, edge: &EdgeRef) -> bool {
    if !is_circular_edge(ui, instance_id, edge) {
        return false;
    }
    let Some(mut dlg) = ui.assembly_replicate_dialog.take() else { return false };
    let t = EdgeTarget::new(instance_id, edge);
    if let Some(pos) = dlg.edge_targets.iter().position(|x| *x == t) {
        dlg.edge_targets.remove(pos);
    } else if let Some(why) = dlg.edge_skip_reason(ui, t) {
        ui.status_banner = format!("Not a replicate target: {why}");
    } else {
        dlg.edge_targets.push(t);
    }
    ui.assembly_replicate_dialog = Some(dlg);
    ui.geometry_dirty = true;
    ui.overlay_dirty = true;
    true
}

/// Hover filter: only faces the node would accept light up while the dialog is open.
pub fn hover_allowed(ui: &mut ClientUiState, key: FaceKey) -> bool {
    let Some(mut dlg) = ui.assembly_replicate_dialog.take() else { return true };
    let ok = dlg.skip_reason(ui, key).is_none();
    ui.assembly_replicate_dialog = Some(dlg);
    ok
}

/// Viewport click on `key` while the dialog is open: toggles it as a target (removing is
/// always allowed; adding only matching faces).
pub fn click_target(ui: &mut ClientUiState, key: FaceKey) {
    let Some(mut dlg) = ui.assembly_replicate_dialog.take() else { return };
    if dlg.targets.contains(&key) {
        click(&mut dlg.targets, key, ClickMode::Toggle);
    } else if let Some(why) = dlg.skip_reason(ui, key) {
        ui.status_banner = format!("Not a replicate target: {why}");
    } else {
        dlg.targets.push(key);
    }
    ui.assembly_replicate_dialog = Some(dlg);
    ui.geometry_dirty = true;
    ui.overlay_dirty = true;
}

/// `ServerResponse::ReplicateReport`: banner + report window.
pub fn on_report(
    ui: &mut ClientUiState,
    created: Vec<u64>,
    skipped: Vec<(u64, FaceId, String)>,
    skipped_edges: Vec<(u64, EdgeId, String)>,
) {
    let n_skipped = skipped.len() + skipped_edges.len();
    ui.status_banner = if n_skipped == 0 {
        format!("Replicate: created {} instance(s)", created.len())
    } else {
        format!("Replicate: created {} instance(s), skipped {n_skipped} target(s)", created.len())
    };
    ui.replicate_report = Some(ReplicateReportView { created: created.len(), skipped, skipped_edges });
}

fn instance_name(ui: &ClientUiState, id: u64) -> String {
    ui.snapshot
        .assembly_instances
        .iter()
        .find(|i| i.instance_id == id)
        .map(|i| i.name.clone())
        .unwrap_or_else(|| format!("Instance {id}"))
}

fn describe(seed: &ReplicateSeed) -> String {
    if seed.seed_face == 0
        && let Some(e) = &seed.edge
    {
        return format!("circular edge, radius {:.3} mm", e.sig.radius_mm);
    }
    let sig = &seed.sig;
    match sig.surface {
        1 => format!("planar face, area {:.2} mm^2", sig.size),
        2 => format!("cylindrical face, radius {:.3} mm", sig.radius_mm),
        _ => format!("face, area {:.2} mm^2", sig.size),
    }
}

/// The Replicate dialog (assembly tabs).
pub fn draw_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.assembly_replicate_dialog.take() else { return };
    let targets_before = (dlg.targets.clone(), dlg.edge_targets.clone());
    let mut keep_open = true;
    egui::Window::new("Replicate")
        .default_pos(crate::widgets::dialog_pos(ctx))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.weak("Copies the source instance onto every picked hole or face that matches the seed mate's.");
            ui.separator();

            let mate_label = |m: &AssemblyMateSpec| {
                format!("{} ({} <-> {})", m.name, instance_name(ui_state, m.instance_a), instance_name(ui_state, m.instance_b))
            };
            let current = dlg
                .seed_mate_id
                .and_then(|id| ui_state.snapshot.assembly_mates.iter().find(|m| m.id == id))
                .map(mate_label)
                .unwrap_or_else(|| "(pick a mate)".into());
            // The seed is picked by clicking the mate in the assembly tree or the viewport; the
            // box shows it (no list to choose from).
            let chips: Vec<String> = dlg.seed_mate_id.map(|_| current.clone()).into_iter().collect();
            let (_, removed) = crate::feature_dialogs::selection_box(
                ui,
                "Seed Mate",
                dlg.seed_mate_id.is_none(),
                &chips,
                "Click a mate in the tree or the viewport to use it as the seed.",
            );
            if removed.is_some() {
                dlg.seed_mate_id = None;
                dlg.clear_targets();
            }
            if let Some(m) = dlg.seed_mate_id.and_then(|id| ui_state.snapshot.assembly_mates.iter().find(|m| m.id == id)).cloned() {
                ui.horizontal(|ui| {
                    ui.label("Source (copied):");
                    for side in [m.instance_a, m.instance_b] {
                        if ui.radio(dlg.source_instance_id == Some(side), instance_name(ui_state, side)).clicked()
                            && dlg.source_instance_id != Some(side)
                        {
                            dlg.source_instance_id = Some(side);
                            dlg.clear_targets();
                        }
                    }
                });
            }
            if ui.small_button("Use Selection").on_hover_text("Seed from the selected mate or instance").clicked() {
                dlg = ReplicateDialogState::from_selection(ui_state);
            }

            ui.separator();
            match dlg.seed(ui_state) {
                Ok(seed) => {
                    ui.label(format!("Seed: {} on {}", describe(&seed), instance_name(ui_state, seed.target_instance)));
                    let n = dlg.valid_targets(ui_state).len() + dlg.valid_edge_targets(ui_state).len();
                    ui.label(RichText::new(format!("Targets: {n} matching hole(s) / face(s)")).color(Color32::from_rgb(46, 204, 113)));
                    let invalid = (dlg.targets.len() + dlg.edge_targets.len()).saturating_sub(n);
                    if invalid > 0 {
                        ui.colored_label(Color32::from_rgb(241, 196, 15), format!("{invalid} picked target(s) no longer match"));
                    }
                    ui.weak("Click matching holes (their circular edge) or faces in the viewport (click again to remove).");
                }
                Err(e) => {
                    ui.colored_label(Color32::from_rgb(231, 76, 60), e);
                }
            }
            if !(dlg.targets.is_empty() && dlg.edge_targets.is_empty()) && ui.small_button("Clear Targets").clicked() {
                dlg.clear_targets();
            }

            ui.separator();
            ui.horizontal(|ui| {
                let req = dlg.request(ui_state);
                if ui.add_enabled(req.is_some() && !ui_state.is_read_only(), egui::Button::new("OK")).clicked()
                    && let Some(req) = req
                {
                    rpc.send(req);
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });
    if (&dlg.targets, &dlg.edge_targets) != (&targets_before.0, &targets_before.1) {
        // Target highlight is part of the scene sync.
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
    if keep_open {
        ui_state.assembly_replicate_dialog = Some(dlg);
    } else {
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

/// The node's report: created count and every skipped target with its reason.
pub fn draw_report(ctx: &egui::Context, ui_state: &mut ClientUiState) {
    let Some(report) = ui_state.replicate_report.take() else { return };
    let mut open = true;
    let mut close = false;
    egui::Window::new("Replicate Result")
        .collapsible(false)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .open(&mut open)
        .show_dialog(ctx, |ui| {
            ui.label(format!("Created {} instance(s).", report.created));
            let n_skipped = report.skipped.len() + report.skipped_edges.len();
            if n_skipped > 0 {
                ui.separator();
                ui.label(RichText::new(format!("Skipped {n_skipped} target(s):")).strong());
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    for (iid, fid, why) in &report.skipped {
                        ui.label(format!("{} face #{fid}: {why}", instance_name(ui_state, *iid)));
                    }
                    for (iid, eid, why) in &report.skipped_edges {
                        ui.label(format!("{} edge #{eid}: {why}", instance_name(ui_state, *iid)));
                    }
                });
            }
            if ui.button("Close").clicked() {
                close = true;
            }
        });
    if open && !close {
        ui_state.replicate_report = Some(report);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembly_drag::tests::inst;
    use crate::selection::FaceKey;
    use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind};
    use inventia_math::{AssemblyMateKind, MateFrame};

    fn mate(id: u64, a: u64, b: u64) -> AssemblyMateSpec {
        // Connector on the top face (#7) of the 10 x 10 plate, at its center.
        let f = MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        AssemblyMateSpec {
            id,
            name: format!("M{id}"),
            kind: AssemblyMateKind::Fastened,
            instance_a: a,
            connector_a: f,
            instance_b: b,
            connector_b: f,
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        }
    }

    fn three_plates() -> ClientUiState {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog = vec![inventia_protocol::CatalogPartEntry {
            tab_id: 1,
            tab_name: "P".into(),
            part: crate::measure::tests::plate_part(),
            instance_id: None,
        }];
        ui.snapshot.assembly_instances =
            vec![inst(1, [0.0; 3], [0.0; 3]), inst(2, [0.0, 0.0, 5.0], [0.0; 3]), inst(3, [30.0, 0.0, 0.0], [0.0; 3])];
        ui.snapshot.assembly_mates = vec![mate(10, 2, 1)];
        ui
    }

    #[test]
    fn skip_rules_match_the_node() {
        let seed = ReplicateSeed { target_instance: 1, seed_face: 7, sig: MateAnchorSignature::default(), edge: None };
        assert_eq!(target_skip_reason(&seed, 2, FaceKey::part(1, 7), || true), Some("not an assembly face"));
        assert_eq!(target_skip_reason(&seed, 2, FaceKey::instance(2, 7), || true), Some("face of the source instance"));
        assert_eq!(target_skip_reason(&seed, 2, FaceKey::instance(1, 7), || true), Some("already mated by the seed"));
        assert!(target_skip_reason(&seed, 2, FaceKey::instance(3, 7), || false).is_some());
        assert_eq!(target_skip_reason(&seed, 2, FaceKey::instance(3, 7), || true), None);
    }

    #[test]
    fn dialog_seeds_from_selection_and_builds_one_request() {
        let mut ui = three_plates();
        ui.selected_instance_ids = vec![2];
        let mut dlg = ReplicateDialogState::from_selection(&ui);
        assert_eq!((dlg.source_instance_id, dlg.seed_mate_id), (Some(2), Some(10)), "single mate is implied");
        let seed = dlg.seed(&ui).expect("seed resolves");
        assert_eq!((seed.target_instance, seed.seed_face), (1, 7));

        dlg.targets = vec![FaceKey::instance(3, 7), FaceKey::instance(1, 7), FaceKey::instance(3, 99), FaceKey::instance(3, 7)];
        assert_eq!(dlg.valid_targets(&ui), vec![FaceKey::instance(3, 7)]);
        let Some(ClientRequest::ReplicateInstance { source_instance_id, seed_mate_id, target_faces, .. }) = dlg.request(&ui) else {
            panic!("expected ReplicateInstance")
        };
        assert_eq!((source_instance_id, seed_mate_id, target_faces), (2, 10, vec![(3, 7)]));

        // Deleted target instance: pruned.
        ui.snapshot.assembly_instances.retain(|i| i.instance_id != 3);
        dlg.prune(&ui);
        assert!(dlg.targets.iter().all(|k| k.owner.instance_id() != Some(3)));
        assert!(dlg.request(&ui).is_none());
    }

    #[test]
    fn report_is_kept_for_display() {
        let mut ui = ClientUiState::default();
        on_report(&mut ui, vec![5, 6], vec![(3, 9, "face differs from the seed face (type or size)".into())], vec![]);
        let r = ui.replicate_report.as_ref().expect("report");
        assert_eq!((r.created, r.skipped.len()), (2, 1));
        assert!(ui.status_banner.contains("skipped 1"));
    }

    #[test]
    fn seed_mate_is_a_selection_box_with_a_removable_chip() {
        use crate::test_ui::UiHarness;
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = three_plates();
        ui.selected_instance_ids = vec![2];
        ui.assembly_replicate_dialog = Some(ReplicateDialogState::from_selection(&ui));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Seed Mate: 1 selected"));
        assert!(h.has_text("M10 (I2 <-> I1) [X]"), "the seed is a chip");
        h.click_text("M10 (I2 <-> I1) [X]", |ctx| draw_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.assembly_replicate_dialog.as_ref().unwrap().seed_mate_id, None);
        h.settle(|ctx| draw_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Seed Mate: 0 selected"));
        assert!(h.has_text("Click a mate in the tree or the viewport"));
        // Picking from the tree fills the box again.
        let m = ui.snapshot.assembly_mates[0].clone();
        ui.assembly_replicate_dialog.as_mut().unwrap().set_seed_mate(&m);
        h.settle(|ctx| draw_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Seed Mate: 1 selected"));
    }

    /// The plate with two holes: radius 2 at (5, 5) (cylinder face 8, rim edge 4) and radius 1
    /// at (2, 8) (cylinder face 9, rim edge 5).
    fn plate_with_two_holes() -> inventia_protocol::PartBody {
        use inventia_math::DVec3;
        use inventia_protocol::{EdgePolyline, FaceDescriptor, FaceSurfaceKind};
        let mut part = crate::measure::tests::plate_part();
        let mut mesh = inventia_protocol::BRepSceneMesh::clone(&part.mesh);
        for (face_id, edge_id, local, cx, cy, r) in [(8, 4, 1, 5.0f32, 5.0f32, 2.0f32), (9, 5, 2, 2.0, 8.0, 1.0)] {
            mesh.faces.push(FaceDescriptor {
                face_id,
                kind: FaceSurfaceKind::Cylinder {
                    axis_origin: DVec3::new(cx as f64, cy as f64, 0.0),
                    axis_dir: DVec3::Z,
                    radius_mm: r as f64,
                },
                area_mm2: 10.0,
            });
            let rim = (0..=32)
                .map(|i| {
                    let a = i as f32 / 32.0 * std::f32::consts::TAU;
                    [cx + r * a.cos(), cy + r * a.sin(), 0.0]
                })
                .collect();
            mesh.edges.push(EdgePolyline { edge_id, part_id: 1, local_edge_index: local, points_mm: rim });
        }
        part.mesh = mesh.into();
        part
    }

    /// With a screw mated into a hole (seed anchored on the hole's circular
    /// edge), the rim EDGE of a same-size hole on another plate is a valid target and is sent as
    /// an EDGE target (not resolved to the hole face); a rim of a different radius is refused.
    #[test]
    fn hole_edges_of_matching_radius_are_replicate_targets() {
        let mut ui = three_plates();
        ui.snapshot.part_catalog[0].part = plate_with_two_holes();
        let frame = MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mut seed = mate(10, 2, 1);
        seed.connector_b = frame;
        seed.anchor_b = Some(MateAnchor {
            part_id: 1,
            kind: MateAnchorKind::CircularEdgeCenter,
            face_id: 0,
            edge_id: 4,
            local_edge_index: 1,
            param: [0.0; 2],
            fallback: frame,
            signature: MateAnchorSignature::default(),
        });
        ui.snapshot.assembly_mates = vec![seed];
        ui.selected_instance_ids = vec![2];
        ui.assembly_replicate_dialog = Some(ReplicateDialogState::from_selection(&ui));
        let rim = |edge_id, local_edge_index| EdgeRef { part_id: 1, edge_id, local_edge_index, midpoint_mm: [0.0; 3], pin: Default::default() };

        assert!(hover_edge_allowed(&mut ui, 3, &rim(4, 1)), "same radius as the seed hole");
        assert!(!hover_edge_allowed(&mut ui, 3, &rim(5, 2)), "a smaller hole does not fit the screw");
        assert!(!hover_edge_allowed(&mut ui, 3, &rim(3, 0)), "a straight edge is no hole");

        assert!(click_edge_target(&mut ui, 3, &rim(4, 1)));
        let rim_target = EdgeTarget { instance_id: 3, edge_id: 4, local_edge_index: 1 };
        assert_eq!(ui.assembly_replicate_dialog.as_ref().unwrap().edge_targets, vec![rim_target]);
        assert!(ui.assembly_replicate_dialog.as_ref().unwrap().targets.is_empty(), "not resolved to the hole face");
        assert!(click_edge_target(&mut ui, 3, &rim(5, 2)), "handled, but refused");
        assert_eq!(ui.assembly_replicate_dialog.as_ref().unwrap().edge_targets.len(), 1);
        assert!(ui.status_banner.starts_with("Not a replicate target"), "{}", ui.status_banner);
        assert!(!click_edge_target(&mut ui, 3, &rim(3, 0)), "not a circular edge: caller falls back to faces");
        let req = ui.assembly_replicate_dialog.as_mut().unwrap().clone().request(&ui);
        let Some(ClientRequest::ReplicateInstance { target_faces, target_edges, .. }) = req else { panic!("{req:?}") };
        assert!(target_faces.is_empty());
        assert_eq!(target_edges, vec![(3, 4, 1)], "the rim is sent as an edge target");
        assert!(click_edge_target(&mut ui, 3, &rim(4, 1)));
        assert!(ui.assembly_replicate_dialog.as_ref().unwrap().edge_targets.is_empty(), "second click removes it");
    }

    /// Rims WITHOUT a hole face (no cylinder face at all): a seed on one rim accepts
    /// rims of the same radius on other plates as edge targets; face targets are refused.
    #[test]
    fn bare_rims_without_a_hole_face_are_edge_targets() {
        use inventia_protocol::EdgePolyline;
        let mut ui = three_plates();
        let mut part = crate::measure::tests::plate_part();
        let mut mesh = inventia_protocol::BRepSceneMesh::clone(&part.mesh);
        for (edge_id, local, cx, cy, r) in [(4u32, 1u32, 5.0f32, 5.0f32, 2.0f32), (5, 2, 2.0, 8.0, 1.0)] {
            let pts = (0..=32)
                .map(|i| {
                    let a = i as f32 / 32.0 * std::f32::consts::TAU;
                    [cx + r * a.cos(), cy + r * a.sin(), 0.0]
                })
                .collect();
            mesh.edges.push(EdgePolyline { edge_id, part_id: 1, local_edge_index: local, points_mm: pts });
        }
        part.mesh = mesh.into();
        ui.snapshot.part_catalog[0].part = part;
        let frame = MateFrame::new([5.0, 5.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mut seed = mate(10, 2, 1);
        seed.connector_b = frame;
        seed.anchor_b = Some(MateAnchor {
            part_id: 1,
            kind: MateAnchorKind::CircularEdgeCenter,
            face_id: 0,
            edge_id: 4,
            local_edge_index: 1,
            param: [0.0; 2],
            fallback: frame,
            signature: MateAnchorSignature::default(),
        });
        ui.snapshot.assembly_mates = vec![seed];
        ui.selected_instance_ids = vec![2];
        let mut dlg = ReplicateDialogState::from_selection(&ui);
        let s = dlg.seed(&ui).expect("a bare rim is a valid seed");
        assert_eq!(s.seed_face, 0, "no hole face");
        assert_eq!(s.edge.map(|e| (e.edge_id, e.local_edge_index)), Some((4, 1)));
        ui.assembly_replicate_dialog = Some(dlg);
        let rim = |edge_id, local_edge_index| EdgeRef { part_id: 1, edge_id, local_edge_index, midpoint_mm: [0.0; 3], pin: Default::default() };

        assert!(hover_edge_allowed(&mut ui, 3, &rim(4, 1)));
        assert!(!hover_edge_allowed(&mut ui, 1, &rim(4, 1)), "the seed's own rim");
        assert!(!hover_edge_allowed(&mut ui, 3, &rim(5, 2)), "other radius");
        assert!(!hover_allowed(&mut ui, FaceKey::instance(3, 7)), "face targets need a seed face");
        assert!(click_edge_target(&mut ui, 3, &rim(4, 1)));
        let req = ui.assembly_replicate_dialog.as_mut().unwrap().clone().request(&ui);
        let Some(ClientRequest::ReplicateInstance { target_edges, .. }) = req else { panic!("{req:?}") };
        assert_eq!(target_edges, vec![(3, 4, 1)]);
    }
}
