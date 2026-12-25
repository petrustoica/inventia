//! Live subassemblies: the instances of one assembly tab standing in another one as a single body
//! (`AssemblyInstance::sub`). They follow their assembly: parts that are added, removed, changed
//! or moved there are so here too.

use std::collections::BTreeMap;

use inventia_math::MateFrame;
use inventia_protocol::{AssemblyInstance, ServerResponse, StudioTabId, SubMember, TreeFolder};

use crate::assembly::{Iso, remove_orphan_relations, solve_tab_mates_dragged};
use crate::{DeleteItemsSet, ServerEngine, StudioTab, ensure_unique_instance_tag};

/// Poses closer than this (mm, degrees) are the same.
const SAME: f64 = 1e-9;

pub(crate) fn folder_kind(tab: StudioTabId) -> String {
    format!("subassembly:{tab}")
}

/// Where a member stands in its own assembly.
pub(crate) fn home(m: &SubMember) -> Iso {
    Iso::new(m.translation_mm, m.rotation_deg)
}

/// Where the whole group stands, as `i` has it.
pub(crate) fn group_pose(i: &AssemblyInstance, m: &SubMember) -> Iso {
    Iso::of_instance(i).mul(&home(m).inverse())
}

/// Members of each group: group -> indices of instances.
pub(crate) fn groups(instances: &[AssemblyInstance]) -> BTreeMap<u64, Vec<usize>> {
    let mut out: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (k, i) in instances.iter().enumerate() {
        if let Some(m) = &i.sub {
            out.entry(m.group).or_default().push(k);
        }
    }
    out
}

/// A connector of member `m`, seen from its group.
pub(crate) fn frame_in_group(m: &SubMember, f: &MateFrame) -> MateFrame {
    let h = home(m);
    let turn = |v: [f64; 3]| h.turn(v);
    MateFrame { origin_local_mm: h.at(f.origin_local_mm), z_axis_local: turn(f.z_axis_local), x_axis_local: turn(f.x_axis_local) }
}

pub(crate) fn place(i: &mut AssemblyInstance, pose: &Iso) {
    let (t, r) = (pose.t.to_array(), pose.euler_deg_near(i.rotation_deg));
    let same = |a: [f64; 3], b: [f64; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < SAME);
    if !same(t, i.translation_mm) || !same(r, i.rotation_deg) {
        (i.translation_mm, i.rotation_deg) = (t, r);
    }
}

/// Puts every group back together around its first member in `moved` (else its first one).
pub(crate) fn hold_together(instances: &mut [AssemblyInstance], moved: &[u64]) {
    for members in groups(instances).into_values() {
        let lead = moved.iter().find_map(|id| members.iter().find(|&&k| instances[k].instance_id == *id)).unwrap_or(&members[0]);
        let Some(pose) = instances[*lead].sub.as_ref().map(|m| group_pose(&instances[*lead], m)) else { continue };
        for &k in members.iter().filter(|k| *k != lead) {
            if let Some(h) = instances[k].sub.as_ref().map(home) {
                place(&mut instances[k], &pose.mul(&h));
            }
        }
    }
}

fn member_of(i: &AssemblyInstance, tab_id: StudioTabId, group: u64) -> SubMember {
    SubMember { group, tab_id, member: i.instance_id, translation_mm: i.translation_mm, rotation_deg: i.rotation_deg }
}

/// Brings one group up to date with `source`, the instances of its assembly. `true`: it changed.
fn follow(tab: &mut StudioTab, group: u64, tab_id: StudioTabId, source: &[AssemblyInstance], ids: &mut inventia_vault::IdAllocator) -> bool {
    let of_group = |i: &AssemblyInstance| i.sub.as_ref().is_some_and(|m| m.group == group);
    let Some(pose) = tab.assembly_instances.iter().find_map(|i| i.sub.as_ref().filter(|m| m.group == group).map(|m| group_pose(i, m))) else { return false };
    let before: Vec<AssemblyInstance> = tab.assembly_instances.iter().filter(|i| of_group(i)).cloned().collect();
    for s in source {
        let sub = member_of(s, tab_id, group);
        let at = pose.mul(&home(&sub));
        match tab.assembly_instances.iter_mut().find(|i| i.sub.as_ref().is_some_and(|m| m.group == group && m.member == s.instance_id)) {
            Some(i) => {
                i.source_tab_id = s.source_tab_id;
                i.source_part_id = s.source_part_id;
                i.external_doc_path.clone_from(&s.external_doc_path);
                i.config_overrides.clone_from(&s.config_overrides);
                i.source_version_tag.clone_from(&s.source_version_tag);
                i.sub = Some(sub);
                place(i, &at);
            }
            None => {
                let mut i = AssemblyInstance { instance_id: ids.next_id(), grounded: false, sub: Some(sub), ..s.clone() };
                ensure_unique_instance_tag(&mut i.name, &tab.assembly_instances);
                place(&mut i, &at);
                tab.assembly_instances.push(i);
            }
        }
    }
    let gone: Vec<u64> =
        tab.assembly_instances.iter().filter(|i| of_group(i) && !i.sub.as_ref().is_some_and(|m| source.iter().any(|s| s.instance_id == m.member))).map(|i| i.instance_id).collect();
    if !gone.is_empty() {
        tab.assembly_instances.retain(|i| !gone.contains(&i.instance_id));
        tab.assembly_mates.retain(|m| m.is_movement_relation() || !(gone.contains(&m.instance_a) || gone.contains(&m.instance_b)));
        remove_orphan_relations(&mut tab.assembly_mates);
    }
    let now: Vec<&AssemblyInstance> = tab.assembly_instances.iter().filter(|i| of_group(i)).collect();
    let changed = now.len() != before.len() || now.iter().zip(&before).any(|(a, b)| *a != b);
    let members: Vec<u64> = now.iter().map(|i| i.instance_id).collect();
    if let Some(f) = tab.folders.iter_mut().find(|f| f.id == group) {
        f.item_ids = members;
    }
    changed
}

impl ServerEngine {
    /// Whether assembly `tab` holds assembly `wanted`, itself or through others.
    fn assembly_holds(&self, tab: StudioTabId, wanted: StudioTabId, depth: usize) -> bool {
        let inside = self.tabs.iter().filter(|t| t.id == tab).flat_map(|t| t.assembly_instances.iter().filter_map(|i| i.sub.as_ref().map(|m| m.tab_id)));
        tab == wanted || (depth > 0 && inside.collect::<std::collections::BTreeSet<_>>().into_iter().any(|t| self.assembly_holds(t, wanted, depth - 1)))
    }

    /// Every subassembly follows its assembly, nested ones too. `true`: something changed.
    pub(crate) fn follow_subassemblies(&mut self) -> bool {
        let mut any = false;
        for _ in 0..self.tabs.len() {
            let mut again = false;
            for ti in 0..self.tabs.len() {
                let mut wanted: BTreeMap<u64, StudioTabId> = BTreeMap::new();
                wanted.extend(self.tabs[ti].assembly_instances.iter().filter_map(|i| i.sub.as_ref().map(|m| (m.group, m.tab_id))));
                let mut changed = false;
                for (group, from) in wanted {
                    // An assembly that is gone or empty for the moment: what stands here stays.
                    let Some(source) = self.tabs.iter().find(|t| t.id == from && t.is_assembly && !t.assembly_instances.is_empty()).map(|t| t.assembly_instances.clone()) else { continue };
                    changed |= follow(&mut self.tabs[ti], group, from, &source, &mut self.ids);
                }
                if changed {
                    self.refresh_assembly_anchors(ti, None, false);
                    solve_tab_mates_dragged(&mut self.tabs[ti], &[]);
                    again = true;
                }
            }
            if !again {
                break;
            }
            any = true;
        }
        if any {
            self.epoch += 1;
        }
        any
    }

    pub(crate) fn handle_insert_subassembly(&mut self, active: StudioTabId, from: StudioTabId, at: Iso, clients: u32) -> (ServerResponse, bool) {
        let refuse = |message: String| (ServerResponse::Error { message }, false);
        let idx = self.tab_index(active);
        if !self.tabs[idx].is_assembly {
            return refuse("Active tab is not an Assembly tab".into());
        }
        let Some(source) = self.tabs.iter().find(|t| t.id == from && t.is_assembly) else {
            return refuse(format!("Tab {from} is not an assembly of this document"));
        };
        let (name, instances) = (source.name.clone(), source.assembly_instances.clone());
        if self.assembly_holds(from, active, self.tabs.len()) {
            return refuse(format!("\"{name}\" cannot go into itself"));
        }
        if instances.is_empty() {
            return refuse(format!("\"{name}\" is empty: put parts into it first"));
        }
        self.epoch += 1;
        self.drag_undo_bases.remove(&active);
        let group = self.ids.next_id();
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let n = 1 + tab.folders.iter().filter(|f| f.kind == folder_kind(from)).count();
        let title = format!("{name} <{n}>");
        tab.folders.push(TreeFolder { id: group, name: title.clone(), kind: folder_kind(from), item_ids: Vec::new(), collapsed: true });
        // One member says where the group stands; the others follow.
        let mut first = AssemblyInstance { instance_id: self.ids.next_id(), grounded: false, sub: Some(member_of(&instances[0], from, group)), ..instances[0].clone() };
        ensure_unique_instance_tag(&mut first.name, &tab.assembly_instances);
        place(&mut first, &at.mul(&Iso::of_instance(&instances[0])));
        tab.assembly_instances.push(first);
        follow(tab, group, from, &instances, &mut self.ids);
        solve_tab_mates_dragged(tab, &[]);
        let tab_name = tab.name.clone();
        self.record_mutation(format!("{tab_name} : Insert \"{title}\""));
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(active, clients))), true)
    }

    pub(crate) fn handle_detach_subassembly(&mut self, active: StudioTabId, folder_id: u64, clients: u32) -> (ServerResponse, bool) {
        let idx = self.tab_index(active);
        let tab = &mut self.tabs[idx];
        if !groups(&tab.assembly_instances).contains_key(&folder_id) {
            return (ServerResponse::Error { message: "This is not a live subassembly".into() }, false);
        }
        self.epoch += 1;
        tab.push_undo();
        for i in tab.assembly_instances.iter_mut().filter(|i| i.sub.as_ref().is_some_and(|m| m.group == folder_id)) {
            i.sub = None;
        }
        let mut title = String::new();
        if let Some(f) = tab.folders.iter_mut().find(|f| f.id == folder_id) {
            f.kind = "instance".into();
            title.clone_from(&f.name);
        }
        let tab_name = tab.name.clone();
        self.record_mutation(format!("{tab_name} : Make \"{title}\" independent"));
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(active, clients))), true)
    }

    /// Deleting a subassembly's folder or any of its parts deletes all of it.
    pub(crate) fn whole_subassemblies(tab: &StudioTab, items: &mut DeleteItemsSet) {
        for (group, members) in groups(&tab.assembly_instances) {
            let ids: Vec<u64> = members.iter().map(|&k| tab.assembly_instances[k].instance_id).collect();
            if items.folder_ids.contains(&group) || ids.iter().any(|id| items.instance_ids.contains(id)) {
                items.instance_ids.extend(ids.into_iter().filter(|id| !items.instance_ids.contains(id)).collect::<Vec<_>>());
                if !items.folder_ids.contains(&group) {
                    items.folder_ids.push(group);
                }
            }
        }
    }
}
