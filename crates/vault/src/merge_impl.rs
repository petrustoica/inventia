//! Merge engine implementation (see the module docs of `merge.rs` and
//! `docs/collaboration.md` §5).
//!
//! Every mergeable item is extracted per side into an ordered map keyed by its
//! [`MergeItemKey`] component and compared by canonical JSON bytes. Output ordering is
//! deterministic: tabs by id; inside a tab: meta, features (by id), feature order, variables,
//! instances, mates, connectors, folders, part appearance; then document custom scripts.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use inventia_protocol::cloud::*;
use inventia_protocol::features::{FeatureNode, PartId};
use inventia_protocol::scene::{SavedStudioTab, StudioTabId};
use serde::Serialize;

use crate::merge::MergeResult;

fn json<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

fn change_kind(base_present: bool, side_present: bool) -> ChangeKind {
    match (base_present, side_present) {
        (false, true) => ChangeKind::Added,
        (true, false) => ChangeKind::Removed,
        _ => ChangeKind::Modified,
    }
}

/// An item together with its canonical bytes.
type Entry<'a, V> = (&'a V, Vec<u8>);

fn same<V>(a: Option<&Entry<'_, V>>, b: Option<&Entry<'_, V>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.1 == y.1,
        _ => false,
    }
}

struct Ctx<'r> {
    resolve: &'r dyn Fn(&MergeItemKey) -> MergeSide,
    /// Clean changes coming from source.
    incoming: Vec<MergeChange>,
    conflicts: Vec<(MergeConflict, MergeSide)>,
    /// Changes taken from source (clean + conflicts resolved to Source), in encounter order.
    applied: Vec<MergeChange>,
}

impl Ctx<'_> {
    fn clean_incoming(&mut self, key: MergeItemKey, kind: ChangeKind, label: String) {
        let ch = MergeChange { key, kind, label };
        self.applied.push(ch.clone());
        self.incoming.push(ch);
    }

    fn conflict(&mut self, key: MergeItemKey, label: String, target_change: ChangeKind, source_change: ChangeKind) -> MergeSide {
        let side = (self.resolve)(&key);
        if side == MergeSide::Source {
            self.applied.push(MergeChange { key: key.clone(), kind: source_change, label: label.clone() });
        }
        self.conflicts.push((
            MergeConflict { key, label, target_change, source_change, default_side: MergeSide::Source },
            side,
        ));
        side
    }

    /// Three-way decision for one item. Returns the chosen value (None = absent).
    fn item<'a, V>(
        &mut self,
        key: MergeItemKey,
        label: impl FnOnce() -> String,
        b: Option<&Entry<'a, V>>,
        t: Option<&Entry<'a, V>>,
        s: Option<&Entry<'a, V>>,
    ) -> Option<&'a V> {
        if same(t, b) {
            if !same(s, b) {
                self.clean_incoming(key, change_kind(b.is_some(), s.is_some()), label());
            }
            return s.map(|e| e.0);
        }
        if same(s, b) || same(t, s) {
            return t.map(|e| e.0);
        }
        let side = self.conflict(
            key,
            label(),
            change_kind(b.is_some(), t.is_some()),
            change_kind(b.is_some(), s.is_some()),
        );
        match side {
            MergeSide::Source => s.map(|e| e.0),
            MergeSide::Target => t.map(|e| e.0),
        }
    }
}

fn index<'a, V: Serialize, K: Ord>(items: &'a [V], key_of: &dyn Fn(&V) -> K) -> BTreeMap<K, Entry<'a, V>> {
    items.iter().map(|v| (key_of(v), (v, json(v)))).collect()
}

/// Item-wise 3-way merge of a keyed list. Returns the surviving items by key.
fn merge_map<'a, V: Serialize, K: Ord + Clone>(
    ctx: &mut Ctx<'_>,
    b: &'a [V],
    t: &'a [V],
    s: &'a [V],
    key_of: &dyn Fn(&V) -> K,
    mk_key: &dyn Fn(&K) -> MergeItemKey,
    label_of: &dyn Fn(&V) -> String,
) -> BTreeMap<K, &'a V> {
    let (bm, tm, sm) = (index(b, key_of), index(t, key_of), index(s, key_of));
    let keys: BTreeSet<K> = bm.keys().chain(tm.keys()).chain(sm.keys()).cloned().collect();
    let mut out = BTreeMap::new();
    for k in keys {
        let (be, te, se) = (bm.get(&k), tm.get(&k), sm.get(&k));
        let any = se.or(te).or(be).map(|e| e.0);
        let label = || any.map(label_of).unwrap_or_default();
        if let Some(v) = ctx.item(mk_key(&k), label, be, te, se) {
            out.insert(k, v);
        }
    }
    out
}

/// 3-way merge of an id sequence restricted to `keep` (the ids that survive the item merge).
///
/// The skeleton is the target order unless only the source reordered the ids common to all
/// three sides (then the source order). If both reordered the common ids differently,
/// `on_conflict` picks the skeleton side. Ids missing from the skeleton are inserted after their
/// nearest preceding already-placed id in the other side's sequence (front if none).
/// Returns the merged order and whether the source order was used as skeleton.
fn merge_order<K: Ord + Clone + Hash>(
    b: &[K],
    t: &[K],
    s: &[K],
    keep: &BTreeSet<K>,
    on_conflict: &mut dyn FnMut() -> MergeSide,
) -> (Vec<K>, bool) {
    let bs: HashSet<&K> = b.iter().collect();
    let ts: HashSet<&K> = t.iter().collect();
    let ss: HashSet<&K> = s.iter().collect();
    let common = |k: &&K| bs.contains(*k) && ts.contains(*k) && ss.contains(*k) && keep.contains(*k);
    let proj = |seq: &[K]| -> Vec<K> {
        let mut seen = HashSet::new();
        seq.iter().filter(common).filter(|k| seen.insert(*k)).cloned().collect()
    };
    let (pb, pt, ps) = (proj(b), proj(t), proj(s));
    let (skeleton, other, from_source) = if ps == pb || pt == ps {
        (t, s, false)
    } else if pt == pb {
        (s, t, true)
    } else {
        match on_conflict() {
            MergeSide::Source => (s, t, true),
            MergeSide::Target => (t, s, false),
        }
    };
    let mut placed: Vec<K> = Vec::with_capacity(keep.len());
    let mut placed_set: HashSet<K> = HashSet::with_capacity(keep.len());
    for k in skeleton {
        if keep.contains(k) && placed_set.insert(k.clone()) {
            placed.push(k.clone());
        }
    }
    for seq in [other, b] {
        for (i, k) in seq.iter().enumerate() {
            if !keep.contains(k) || placed_set.contains(k) {
                continue;
            }
            let pos = seq[..i]
                .iter()
                .rev()
                .find(|p| placed_set.contains(*p))
                .and_then(|p| placed.iter().position(|x| x == p))
                .map_or(0, |i| i + 1);
            placed.insert(pos, k.clone());
            placed_set.insert(k.clone());
        }
    }
    for k in keep {
        if placed_set.insert(k.clone()) {
            placed.push(k.clone());
        }
    }
    (placed, from_source)
}

/// Item merge + order merge for a list whose order matters but has no own merge key.
#[allow(clippy::too_many_arguments)]
fn merge_list<V: Serialize + Clone, K: Ord + Clone + Hash>(
    ctx: &mut Ctx<'_>,
    b: &[V],
    t: &[V],
    s: &[V],
    key_of: &dyn Fn(&V) -> K,
    mk_key: &dyn Fn(&K) -> MergeItemKey,
    label_of: &dyn Fn(&V) -> String,
) -> Vec<V> {
    let merged = merge_map(ctx, b, t, s, key_of, mk_key, label_of);
    let keep: BTreeSet<K> = merged.keys().cloned().collect();
    let ids = |l: &[V]| l.iter().map(key_of).collect::<Vec<_>>();
    let (order, _) = merge_order(&ids(b), &ids(t), &ids(s), &keep, &mut || MergeSide::Target);
    order.iter().filter_map(|k| merged.get(k).map(|v| (*v).clone())).collect()
}

#[derive(Clone, Debug, Default, Serialize)]
struct TabMetaItem {
    name: String,
    kind: inventia_protocol::StudioTabKind,
    /// A Drawing tab's sheet and views merge as one record with the meta.
    drawing: Option<inventia_protocol::DrawingDef>,
    /// A Simulation tab's whole study merges as one record with the meta.
    simulation: Option<inventia_protocol::SimulationDef>,
    /// Datum names / visibility / sizes merge with the tab meta (one record).
    datum_display: inventia_protocol::DatumDisplayTable,
    /// Assembly-level hidden connector ids (display state, one record with the meta).
    hidden_connectors: Vec<u64>,
}

/// The five per-part vectors of a tab combined into one record per part.
#[derive(Clone, Debug, Default, Serialize)]
struct PartAppearance {
    part_id: PartId,
    visible: Option<bool>,
    color_rgba: Option<[f32; 4]>,
    material: Option<inventia_protocol::PartMaterial>,
    transparent: Option<bool>,
    name: Option<String>,
}

fn appearances(tab: Option<&SavedStudioTab>) -> Vec<PartAppearance> {
    let mut m: BTreeMap<PartId, PartAppearance> = BTreeMap::new();
    let Some(tab) = tab else { return Vec::new() };
    fn rec(m: &mut BTreeMap<PartId, PartAppearance>, id: PartId) -> &mut PartAppearance {
        m.entry(id).or_insert_with(|| PartAppearance { part_id: id, ..Default::default() })
    }
    for (id, v) in &tab.part_visibility {
        rec(&mut m, *id).visible = Some(*v);
    }
    for (id, v) in &tab.part_colors {
        rec(&mut m, *id).color_rgba = Some(*v);
    }
    for (id, v) in &tab.part_materials {
        rec(&mut m, *id).material = Some(v.clone());
    }
    for (id, v) in &tab.part_transparencies {
        rec(&mut m, *id).transparent = Some(*v);
    }
    for (id, v) in &tab.part_names {
        rec(&mut m, *id).name = Some(v.clone());
    }
    m.into_values().collect()
}

fn empty_tab(id: StudioTabId, meta: &TabMetaItem) -> SavedStudioTab {
    SavedStudioTab {
        id,
        name: meta.name.clone(),
        kind: meta.kind,
        drawing: meta.drawing.clone(),
        simulation: meta.simulation.clone(),
        features: Vec::new(),
        part_visibility: Vec::new(),
        part_colors: Vec::new(),
        part_materials: Vec::new(),
        assembly_instances: Vec::new(),
        variables: Vec::new(),
        assembly_mates: Vec::new(),
        folders: Vec::new(),
        mate_references: Vec::new(),
        part_transparencies: Vec::new(),
        part_names: Vec::new(),
        datum_display: meta.datum_display.clone(),
        hidden_connectors: meta.hidden_connectors.clone(),
        part_ids: Vec::new(),
    }
}

/// Merge the contents of a tab present on both target and source (`b = None` when it was
/// added on both sides independently).
fn merge_tab(ctx: &mut Ctx<'_>, b: Option<&SavedStudioTab>, t: &SavedStudioTab, s: &SavedStudioTab) -> SavedStudioTab {
    let tab_id = t.id;
    let meta_of = |x: &SavedStudioTab| TabMetaItem {
        name: x.name.clone(),
        kind: x.kind,
        drawing: x.drawing.clone(),
        simulation: x.simulation.clone(),
        datum_display: x.datum_display.clone(),
        hidden_connectors: x.hidden_connectors.clone(),
    };
    let (bm, tm, sm) = (b.map(meta_of), meta_of(t), meta_of(s));
    let (bme, tme, sme) = (bm.as_ref().map(|m| (m, json(m))), (&tm, json(&tm)), (&sm, json(&sm)));
    let label_name = sm.name.clone();
    let meta = ctx
        .item(MergeItemKey::TabMeta { tab_id }, || label_name.clone(), bme.as_ref(), Some(&tme), Some(&sme))
        .cloned()
        .unwrap_or_else(|| tm.clone());
    let tab_name = meta.name.clone();
    let prefix = |s: &str| format!("{tab_name} / {s}");
    let mut out = empty_tab(tab_id, &meta);
    // Bookkeeping, never a conflict: the target's ids stay, the source adds those of its own new
    // features. An id both sides gave out is settled on load (`PartIds::from_entries`).
    out.part_ids = t.part_ids.clone();
    out.part_ids.extend(s.part_ids.iter().filter(|e| !t.part_ids.iter().any(|x| (x.feature_id, x.index) == (e.feature_id, e.index))));

    let empty: Vec<FeatureNode> = Vec::new();
    let bf = b.map_or(&empty[..], |b| &b.features[..]);
    // Features by id + feature order.
    let features = merge_map(
        ctx,
        bf,
        &t.features,
        &s.features,
        &|f: &FeatureNode| f.id(),
        &|id: &u64| MergeItemKey::Feature { tab_id, feature_id: *id },
        &|f: &FeatureNode| prefix(f.name()),
    );
    let keep: BTreeSet<u64> = features.keys().copied().collect();
    let ids = |l: &[FeatureNode]| l.iter().map(FeatureNode::id).collect::<Vec<_>>();
    let order_key = MergeItemKey::FeatureOrder { tab_id };
    let order_label = prefix("Feature order");
    let mut conflict_side = None;
    let (order, from_source) = merge_order(&ids(bf), &ids(&t.features), &ids(&s.features), &keep, &mut || {
        let side = ctx.conflict(order_key.clone(), order_label.clone(), ChangeKind::Modified, ChangeKind::Modified);
        conflict_side = Some(side);
        side
    });
    if from_source && conflict_side.is_none() {
        ctx.clean_incoming(order_key, ChangeKind::Modified, order_label);
    }
    out.features = order.iter().filter_map(|id| features.get(id).map(|f| (*f).clone())).collect();

    macro_rules! list {
        ($field:ident, $key_ty:ty, $key_of:expr, $mk:expr, $label:expr) => {{
            let empty = Vec::new();
            let bl = b.map_or(&empty[..], |b| &b.$field[..]);
            merge_list::<_, $key_ty>(ctx, bl, &t.$field, &s.$field, &$key_of, &$mk, &$label)
        }};
    }
    out.variables = list!(
        variables,
        String,
        |v: &inventia_math::StudioVariable| v.name.clone(),
        |n: &String| MergeItemKey::Variable { tab_id, name: n.clone() },
        |v: &inventia_math::StudioVariable| prefix(&format!("#{}", v.name))
    );
    out.assembly_instances = list!(
        assembly_instances,
        u64,
        |v: &inventia_protocol::scene::AssemblyInstance| v.instance_id,
        |id: &u64| MergeItemKey::Instance { tab_id, instance_id: *id },
        |v: &inventia_protocol::scene::AssemblyInstance| prefix(&v.name)
    );
    out.assembly_mates = list!(
        assembly_mates,
        u64,
        |v: &inventia_math::AssemblyMateSpec| v.id,
        |id: &u64| MergeItemKey::Mate { tab_id, mate_id: *id },
        |v: &inventia_math::AssemblyMateSpec| prefix(&v.name)
    );
    out.mate_references = list!(
        mate_references,
        u64,
        |v: &inventia_protocol::scene::MateReferenceDef| v.id,
        |id: &u64| MergeItemKey::MateReference { tab_id, connector_id: *id },
        |v: &inventia_protocol::scene::MateReferenceDef| prefix(&v.name)
    );
    out.folders = list!(
        folders,
        u64,
        |v: &inventia_protocol::scene::TreeFolder| v.id,
        |id: &u64| MergeItemKey::Folder { tab_id, folder_id: *id },
        |v: &inventia_protocol::scene::TreeFolder| prefix(&format!("Folder {}", v.name))
    );

    let (ba, ta, sa) = (appearances(b), appearances(Some(t)), appearances(Some(s)));
    let parts = merge_map(
        ctx,
        &ba,
        &ta,
        &sa,
        &|p: &PartAppearance| p.part_id,
        &|id: &PartId| MergeItemKey::PartAppearance { tab_id, part_id: *id },
        &|p: &PartAppearance| match &p.name {
            Some(n) => prefix(&format!("{n} appearance")),
            None => prefix(&format!("Part {} appearance", p.part_id)),
        },
    );
    for (id, p) in parts {
        if let Some(v) = p.visible {
            out.part_visibility.push((id, v));
        }
        if let Some(v) = p.color_rgba {
            out.part_colors.push((id, v));
        }
        if let Some(v) = &p.material {
            out.part_materials.push((id, v.clone()));
        }
        if let Some(v) = p.transparent {
            out.part_transparencies.push((id, v));
        }
        if let Some(v) = &p.name {
            out.part_names.push((id, v.clone()));
        }
    }
    out
}

fn tabs_by_id(st: &DocumentState) -> BTreeMap<StudioTabId, &SavedStudioTab> {
    st.tabs.iter().map(|t| (t.id, t)).collect()
}

fn run<'r>(
    base: Option<&DocumentState>,
    target: &DocumentState,
    source: &DocumentState,
    resolve: &'r dyn Fn(&MergeItemKey) -> MergeSide,
) -> (DocumentState, Ctx<'r>) {
    let canon = |s: &DocumentState| {
        let mut c = s.clone();
        c.canonicalize();
        c
    };
    let b = base.map(canon).unwrap_or_default();
    let (t, s) = (canon(target), canon(source));
    let mut ctx = Ctx { resolve, incoming: Vec::new(), conflicts: Vec::new(), applied: Vec::new() };

    let (bt, tt, stabs) = (tabs_by_id(&b), tabs_by_id(&t), tabs_by_id(&s));
    let ids: BTreeSet<StudioTabId> = bt.keys().chain(tt.keys()).chain(stabs.keys()).copied().collect();
    let mut tabs = Vec::with_capacity(ids.len());
    for id in ids {
        let key = MergeItemKey::Tab { tab_id: id };
        match (bt.get(&id).copied(), tt.get(&id).copied(), stabs.get(&id).copied()) {
            (bb, Some(tx), Some(sx)) => tabs.push(merge_tab(&mut ctx, bb, tx, sx)),
            (None, Some(tx), None) => tabs.push(tx.clone()),
            (None, None, Some(sx)) => {
                ctx.clean_incoming(key, ChangeKind::Added, sx.name.clone());
                tabs.push(sx.clone());
            }
            (Some(_), None, None) | (None, None, None) => {}
            (Some(bx), Some(tx), None) => {
                if json(bx) == json(tx) {
                    ctx.clean_incoming(key, ChangeKind::Removed, bx.name.clone());
                } else if ctx.conflict(key, tx.name.clone(), ChangeKind::Modified, ChangeKind::Removed)
                    == MergeSide::Target
                {
                    tabs.push(tx.clone());
                }
            }
            (Some(bx), None, Some(sx)) => {
                if json(bx) != json(sx)
                    && ctx.conflict(key, sx.name.clone(), ChangeKind::Removed, ChangeKind::Modified)
                        == MergeSide::Source
                {
                    tabs.push(sx.clone());
                }
            }
        }
    }

    let scripts = merge_map(
        &mut ctx,
        &b.custom_scripts,
        &t.custom_scripts,
        &s.custom_scripts,
        &|f: &inventia_protocol::features::CustomScriptManifest| f.uuid.clone(),
        &|u: &String| MergeItemKey::CustomScript { uuid: u.clone() },
        &|f: &inventia_protocol::features::CustomScriptManifest| format!("Custom script {}", f.name),
    );
    let custom_scripts = scripts.into_values().cloned().collect();

    let has = |id: StudioTabId| tabs.iter().any(|x| x.id == id);
    let active_tab_id = if has(t.active_tab_id) {
        t.active_tab_id
    } else if has(s.active_tab_id) {
        s.active_tab_id
    } else {
        tabs.first().map_or(t.active_tab_id, |x| x.id)
    };
    let mut state = DocumentState { tabs, active_tab_id, custom_scripts };
    state.canonicalize();
    (state, ctx)
}

pub(crate) fn diff_states(base: &DocumentState, other: &DocumentState) -> Vec<MergeChange> {
    let resolve = |_: &MergeItemKey| MergeSide::Source;
    let (_, ctx) = run(Some(base), base, other, &resolve);
    ctx.incoming
}

pub(crate) fn preview_merge(
    base: Option<&DocumentState>,
    target: &DocumentState,
    source: &DocumentState,
    source_branch: &str,
    target_branch: &str,
) -> MergePreview {
    let resolve = |_: &MergeItemKey| MergeSide::Source;
    let (_, ctx) = run(base, target, source, &resolve);
    MergePreview {
        source_branch: source_branch.to_string(),
        target_branch: target_branch.to_string(),
        base_commit: None,
        incoming: ctx.incoming,
        conflicts: ctx.conflicts.into_iter().map(|(c, _)| c).collect(),
        up_to_date: false,
        fast_forward: false,
    }
}

pub(crate) fn merge_states(
    base: Option<&DocumentState>,
    target: &DocumentState,
    source: &DocumentState,
    resolutions: &[(MergeItemKey, MergeSide)],
) -> MergeResult {
    let map: HashMap<&MergeItemKey, MergeSide> = resolutions.iter().map(|(k, s)| (k, *s)).collect();
    let resolve = |k: &MergeItemKey| map.get(k).copied().unwrap_or(MergeSide::Source);
    let (state, ctx) = run(base, target, source, &resolve);
    MergeResult { state, resolved_conflicts: ctx.conflicts, applied: ctx.applied }
}
