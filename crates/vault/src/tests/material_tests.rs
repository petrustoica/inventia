//! Per-part materials (`SavedStudioTab::part_materials`) live in the tab meta, survive a
//! vault write / read and a commit, and 3-way merge per part with the part's appearance record.

use inventia_protocol::{PartId, PartMaterial};
use inventia_protocol::cloud::*;

use super::*;
use crate::{Vault, merge_states};

const T: u64 = 1;

fn custom_steel() -> PartMaterial {
    PartMaterial { name: "Custom Steel S235".into(), yield_strength_mpa: 250.0, ..PartMaterial::steel() }
}

fn base() -> DocumentState {
    let mut t = tab(T, "Part Studio 1", vec![fillet(10, "Fillet 1", 1.0)]);
    t.part_materials = vec![(2, PartMaterial::abs()), (1, PartMaterial::aluminum_6061())];
    state(vec![t])
}

/// Part materials of the tab, sorted by part id.
fn materials(s: &DocumentState) -> Vec<(PartId, PartMaterial)> {
    let mut m = s.tabs.iter().find(|t| t.id == T).map(|t| t.part_materials.clone()).unwrap_or_default();
    m.sort_by_key(|p| p.0);
    m
}

#[test]
fn part_materials_survive_write_read_and_commit() {
    let v = Vault::open_in_memory().unwrap();
    let mut st = base();
    st.tabs[0].part_materials.push((3, custom_steel()));
    let back = v.read_tree(&v.write_state(&st).unwrap()).unwrap();
    assert_eq!(materials(&back), vec![(1, PartMaterial::aluminum_6061()), (2, PartMaterial::abs()), (3, custom_steel())]);

    let c = v.commit_state("d", "main", None, &st, meta("a@x", "materials"), false).unwrap();
    assert_eq!(materials(&v.state_at(&c.hash).unwrap()), materials(&back));
}

#[test]
fn part_materials_merge_per_part() {
    let b = base();
    let mut t = b.clone();
    t.tabs[0].part_materials[0].1 = PartMaterial::steel(); // part 2
    let mut s = b.clone();
    s.tabs[0].part_materials[1].1 = custom_steel(); // part 1
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty(), "different parts: no conflict");
    assert_eq!(materials(&r.state), vec![(1, custom_steel()), (2, PartMaterial::steel())]);

    // Both sides change part 2's material: one conflict on its appearance record.
    let mut s2 = b.clone();
    s2.tabs[0].part_materials[0].1 = PartMaterial::library_material("PETG").unwrap();
    let key = MergeItemKey::PartAppearance { tab_id: T, part_id: 2 };
    let r = merge_states(Some(&b), &t, &s2, &[(key.clone(), MergeSide::Target)]);
    assert_eq!(r.resolved_conflicts.len(), 1);
    assert_eq!(r.resolved_conflicts[0].0.key, key);
    assert_eq!(materials(&r.state), vec![(1, PartMaterial::aluminum_6061()), (2, PartMaterial::steel())]);
}
