use inventia_protocol::cloud::*;
use inventia_protocol::features::CustomScriptManifest;

use super::*;
use crate::{diff_states, merge_states, preview_merge};

const T: u64 = 1;

fn base() -> DocumentState {
    state(vec![tab(T, "Part Studio 1", vec![fillet(10, "Fillet 1", 1.0), chamfer(11, "Chamfer 1", 1.0)])])
}

fn feature_key(id: u64) -> MergeItemKey {
    MergeItemKey::Feature { tab_id: T, feature_id: id }
}

fn radius(s: &DocumentState, id: u64) -> f64 {
    let t = s.tabs.iter().find(|t| t.id == T).unwrap();
    match t.features.iter().find(|f| f.id() == id).unwrap() {
        inventia_protocol::features::FeatureNode::Fillet(f) => f.radius_mm,
        inventia_protocol::features::FeatureNode::Chamfer(c) => c.dist1_mm,
        _ => unreachable!(),
    }
}

#[test]
fn clean_adds_on_both_sides() {
    let b = base();
    let mut t = b.clone();
    t.tabs[0].features.push(fillet(20, "Fillet T", 2.0));
    let mut s = b.clone();
    s.tabs[0].features.insert(1, chamfer(30, "Chamfer S", 3.0));
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty());
    // Target order kept; source insertion placed after its predecessor (10).
    assert_eq!(feature_ids(&r.state, T), vec![10, 30, 11, 20]);
    assert_eq!(r.applied.len(), 1);
    assert_eq!(r.applied[0].key, feature_key(30));
    assert_eq!(r.applied[0].kind, ChangeKind::Added);
    assert_eq!(r.applied[0].label, "Part Studio 1 / Chamfer S");

    let p = preview_merge(Some(&b), &t, &s, "feat", "main");
    assert_eq!(p.incoming.len(), 1);
    assert!(p.conflicts.is_empty());
    assert_eq!(p.source_branch, "feat");
    assert!(!p.up_to_date && !p.fast_forward);
}

#[test]
fn modify_modify_conflict_both_resolutions() {
    let b = base();
    let mut t = b.clone();
    t.tabs[0].features[0] = fillet(10, "Fillet 1", 5.0);
    let mut s = b.clone();
    s.tabs[0].features[0] = fillet(10, "Fillet 1", 7.0);
    // Unrelated clean change on target is kept either way.
    t.tabs[0].features[1] = chamfer(11, "Chamfer 1", 9.0);

    let p = preview_merge(Some(&b), &t, &s, "s", "t");
    assert_eq!(p.conflicts.len(), 1);
    let c = &p.conflicts[0];
    assert_eq!(c.key, feature_key(10));
    assert_eq!((c.target_change, c.source_change), (ChangeKind::Modified, ChangeKind::Modified));
    assert_eq!(c.default_side, MergeSide::Source);
    assert_eq!(c.label, "Part Studio 1 / Fillet 1");

    let src = merge_states(Some(&b), &t, &s, &[]);
    assert_eq!(radius(&src.state, 10), 7.0);
    assert_eq!(radius(&src.state, 11), 9.0);
    assert_eq!(src.resolved_conflicts[0].1, MergeSide::Source);
    assert_eq!(src.applied.len(), 1);

    let tgt = merge_states(Some(&b), &t, &s, &[(feature_key(10), MergeSide::Target)]);
    assert_eq!(radius(&tgt.state, 10), 5.0);
    assert_eq!(tgt.resolved_conflicts[0].1, MergeSide::Target);
    assert!(tgt.applied.is_empty());
}

#[test]
fn identical_changes_do_not_conflict() {
    let b = base();
    let mut t = b.clone();
    t.tabs[0].features[0] = fillet(10, "Fillet 1", 5.0);
    let s = t.clone();
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty());
    assert!(r.applied.is_empty());
    assert_eq!(canon_json(&r.state), canon_json(&t));
}

#[test]
fn modify_delete_conflicts() {
    let b = base();
    // Target deletes, source modifies.
    let mut t = b.clone();
    t.tabs[0].features.remove(0);
    let mut s = b.clone();
    s.tabs[0].features[0] = fillet(10, "Fillet 1", 3.0);
    let p = preview_merge(Some(&b), &t, &s, "s", "t");
    assert_eq!(p.conflicts.len(), 1);
    assert_eq!((p.conflicts[0].target_change, p.conflicts[0].source_change), (ChangeKind::Removed, ChangeKind::Modified));
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert_eq!(feature_ids(&r.state, T), vec![10, 11], "resurrected at its source position");
    let r = merge_states(Some(&b), &t, &s, &[(feature_key(10), MergeSide::Target)]);
    assert_eq!(feature_ids(&r.state, T), vec![11]);

    // Clean delete from source.
    let t2 = b.clone();
    let mut s2 = b.clone();
    s2.tabs[0].features.remove(1);
    let r = merge_states(Some(&b), &t2, &s2, &[]);
    assert_eq!(feature_ids(&r.state, T), vec![10]);
    assert_eq!(r.applied[0].kind, ChangeKind::Removed);
}

#[test]
fn feature_order_merges() {
    let b = state(vec![tab(T, "PS", vec![fillet(1, "A", 1.0), fillet(2, "B", 1.0), fillet(3, "C", 1.0)])]);
    // Source reorders, target adds at the end -> source order + target add.
    let mut s = b.clone();
    s.tabs[0].features.swap(0, 2); // C B A
    let mut t = b.clone();
    t.tabs[0].features.push(fillet(4, "D", 1.0));
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty());
    // D follows its target predecessor C, which the source moved to the front.
    assert_eq!(feature_ids(&r.state, T), vec![3, 4, 2, 1]);
    assert!(r.applied.iter().any(|c| c.key == MergeItemKey::FeatureOrder { tab_id: T }));

    // Both reorder differently -> FeatureOrder conflict.
    let mut t2 = b.clone();
    t2.tabs[0].features.swap(0, 1); // B A C
    t2.tabs[0].features.push(fillet(5, "E", 1.0));
    let mut s2 = s.clone(); // C B A
    s2.tabs[0].features.insert(1, fillet(6, "F", 1.0)); // C F B A
    let key = MergeItemKey::FeatureOrder { tab_id: T };
    let p = preview_merge(Some(&b), &t2, &s2, "s", "t");
    assert_eq!(p.conflicts.iter().map(|c| c.key.clone()).collect::<Vec<_>>(), vec![key.clone()]);
    let src = merge_states(Some(&b), &t2, &s2, &[]);
    assert_eq!(feature_ids(&src.state, T), vec![3, 5, 6, 2, 1]);
    let tgt = merge_states(Some(&b), &t2, &s2, &[(key, MergeSide::Target)]);
    assert_eq!(feature_ids(&tgt.state, T), vec![2, 1, 3, 6, 5]);
}

#[test]
fn variables_instances_and_appearance() {
    let mut b = base();
    b.tabs[0].variables = vec![variable("w", "10mm", 10.0), variable("h", "#w*2", 20.0)];
    b.tabs[0].assembly_instances = vec![instance(100, "Bolt <1>", 0.0)];
    b.tabs[0].part_colors = vec![(1, [1.0, 0.0, 0.0, 1.0])];
    let mut t = b.clone();
    t.tabs[0].variables[0] = variable("w", "12mm", 12.0);
    t.tabs[0].assembly_instances.push(instance(200, "Nut <1>", 5.0));
    t.tabs[0].part_names = vec![(1, "Housing".into())];
    let mut s = b.clone();
    s.tabs[0].variables.push(variable("d", "#h+1", 21.0));
    s.tabs[0].assembly_instances[0] = instance(100, "Bolt <1>", 40.0);
    s.tabs[0].assembly_instances.push(instance(300, "Washer <1>", 1.0));
    s.tabs[0].part_colors = vec![(1, [0.0, 0.0, 1.0, 1.0])];
    let r = merge_states(Some(&b), &t, &s, &[]);
    let rt = &r.state.tabs[0];
    assert_eq!(rt.variables.iter().map(|v| v.expression.as_str()).collect::<Vec<_>>(), vec!["12mm", "#w*2", "#h+1"]);
    assert_eq!(rt.assembly_instances.iter().map(|i| i.instance_id).collect::<Vec<_>>(), vec![100, 300, 200]);
    assert_eq!(rt.assembly_instances[0].translation_mm[0], 40.0);
    // Both changed part 1's appearance record (name on target, color on source) -> conflict.
    assert_eq!(r.resolved_conflicts.len(), 1);
    assert_eq!(r.resolved_conflicts[0].0.key, MergeItemKey::PartAppearance { tab_id: T, part_id: 1 });
    assert_eq!(rt.part_colors, vec![(1, [0.0, 0.0, 1.0, 1.0])]);
    assert!(rt.part_names.is_empty());
    let r2 = merge_states(Some(&b), &t, &s, &[(MergeItemKey::PartAppearance { tab_id: T, part_id: 1 }, MergeSide::Target)]);
    assert_eq!(r2.state.tabs[0].part_names, vec![(1, "Housing".to_string())]);
    let keys: Vec<MergeItemKey> = r.applied.iter().map(|c| c.key.clone()).collect();
    assert!(keys.contains(&MergeItemKey::Variable { tab_id: T, name: "d".into() }));
    assert!(keys.contains(&MergeItemKey::Instance { tab_id: T, instance_id: 100 }));
    assert!(keys.contains(&MergeItemKey::Instance { tab_id: T, instance_id: 300 }));
}

#[test]
fn datum_display_merges_with_tab_meta() {
    use inventia_protocol::DatumKind;
    use inventia_protocol::datum::{apply_datum_display, datum_name, datum_visible};
    let b = base();
    let t = b.clone();
    let mut s = b.clone();
    apply_datum_display(&mut s.tabs[0].datum_display, DatumKind::Top, Some("Floor"), Some(false), None);
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty());
    let rt = &r.state.tabs[0];
    assert_eq!(datum_name(&rt.datum_display, DatumKind::Top), "Floor");
    assert!(!datum_visible(&rt.datum_display, DatumKind::Top));
    assert!(r.applied.iter().any(|c| c.key == MergeItemKey::TabMeta { tab_id: T }));
}

#[test]
fn whole_tab_add_and_remove() {
    let mut b = base();
    b.tabs.push(tab(2, "Part Studio 2", vec![fillet(40, "F40", 1.0)]));
    // Source adds tab 3 and removes untouched tab 2.
    let t = b.clone();
    let mut s = b.clone();
    s.tabs.retain(|x| x.id != 2);
    s.tabs.push(tab(3, "Assembly 1", vec![]));
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert_eq!(r.state.tabs.iter().map(|x| x.id).collect::<Vec<_>>(), vec![1, 3]);
    assert!(r.applied.iter().any(|c| c.key == MergeItemKey::Tab { tab_id: 3 } && c.kind == ChangeKind::Added));
    assert!(r.applied.iter().any(|c| c.key == MergeItemKey::Tab { tab_id: 2 } && c.kind == ChangeKind::Removed));

    // Source removes tab 2 while target modified a feature inside it -> Tab conflict.
    let mut t2 = b.clone();
    t2.tabs[1].features[0] = fillet(40, "F40", 8.0);
    let p = preview_merge(Some(&b), &t2, &s, "s", "t");
    let c = p.conflicts.iter().find(|c| c.key == MergeItemKey::Tab { tab_id: 2 }).unwrap();
    assert_eq!((c.target_change, c.source_change), (ChangeKind::Modified, ChangeKind::Removed));
    let src = merge_states(Some(&b), &t2, &s, &[]);
    assert!(!src.state.tabs.iter().any(|x| x.id == 2));
    let tgt = merge_states(Some(&b), &t2, &s, &[(MergeItemKey::Tab { tab_id: 2 }, MergeSide::Target)]);
    assert_eq!(feature_ids(&tgt.state, 2), vec![40]);

    // Target removed tab, source modified it.
    let mut t3 = b.clone();
    t3.tabs.retain(|x| x.id != 2);
    let r3 = merge_states(Some(&b), &t3, &t2, &[]);
    assert_eq!(feature_ids(&r3.state, 2), vec![40], "source wins: tab kept with source content");
    // Tab rename is a TabMeta change.
    let mut s4 = b.clone();
    s4.tabs[0].name = "Renamed".into();
    let r4 = merge_states(Some(&b), &b, &s4, &[]);
    assert_eq!(r4.state.tabs[0].name, "Renamed");
    assert_eq!(r4.applied[0].key, MergeItemKey::TabMeta { tab_id: T });
}

#[test]
fn unrelated_histories_and_custom_scripts() {
    let t = state(vec![tab(T, "PS", vec![fillet(10, "Fillet 1", 1.0)])]);
    let mut s = state(vec![tab(T, "PS", vec![fillet(10, "Fillet 1", 2.0), chamfer(12, "C", 1.0)]), tab(9, "Other", vec![])]);
    s.custom_scripts.push(CustomScriptManifest {
        uuid: "u-1".into(),
        name: "Gear".into(),
        description: String::new(),
        author_email: "a@x".into(),
        script_py: "pass".into(),
        params: vec![],
    });
    let p = preview_merge(None, &t, &s, "s", "t");
    assert_eq!(p.conflicts.len(), 1);
    assert_eq!((p.conflicts[0].target_change, p.conflicts[0].source_change), (ChangeKind::Added, ChangeKind::Added));
    let r = merge_states(None, &t, &s, &[]);
    assert_eq!(feature_ids(&r.state, T), vec![10, 12]);
    assert_eq!(r.state.tabs.len(), 2);
    assert_eq!(r.state.custom_scripts.len(), 1);
    assert!(r.applied.iter().any(|c| c.key == MergeItemKey::CustomScript { uuid: "u-1".into() }));
}

#[test]
fn diff_and_determinism() {
    let b = base();
    let mut o = b.clone();
    o.tabs[0].features[0] = fillet(10, "Fillet 1", 4.0);
    o.tabs[0].features.push(chamfer(12, "Chamfer 2", 1.0));
    o.tabs.push(tab(5, "PS 5", vec![]));
    let d = diff_states(&b, &o);
    assert_eq!(
        d.iter().map(|c| (c.key.clone(), c.kind)).collect::<Vec<_>>(),
        vec![
            (feature_key(10), ChangeKind::Modified),
            (feature_key(12), ChangeKind::Added),
            (MergeItemKey::Tab { tab_id: 5 }, ChangeKind::Added),
        ]
    );
    assert!(diff_states(&b, &b).is_empty());

    let mut t = b.clone();
    t.tabs[0].features.push(fillet(13, "X", 1.0));
    let a1 = merge_states(Some(&b), &t, &o, &[]);
    let a2 = merge_states(Some(&b), &t, &o, &[]);
    assert_eq!(canon_json(&a1.state), canon_json(&a2.state));
    assert_eq!(a1.applied, a2.applied);
    // Merging is idempotent w.r.t. the merged result.
    let again = merge_states(Some(&b), &a1.state, &o, &[]);
    assert_eq!(canon_json(&again.state), canon_json(&a1.state));
    assert!(again.resolved_conflicts.is_empty());
}
