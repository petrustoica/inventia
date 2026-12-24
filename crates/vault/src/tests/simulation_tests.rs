//! A Simulation tab's study is stored in the tab meta, survives a vault write / read
//! and a commit, and merges as one record with the meta.

use inventia_protocol::cloud::*;
use inventia_protocol::{
    SimBody, SimBodyRef, SimContact, SimContactKind, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad,
    SimLoadKind, SimMaterial, SimulationDef, SimulationSource, StudioTabKind,
};

use super::*;
use crate::{Vault, merge_states};

const SIM: u64 = 5;

fn study(force_n: f64) -> SimulationDef {
    let a = SimBodyRef::Instance { instance_id: 100 };
    let b = SimBodyRef::Instance { instance_id: 101 };
    SimulationDef {
        source: Some(SimulationSource::Assembly { tab_id: 2 }),
        bodies: vec![SimBody { body: a, material: Some(SimMaterial::steel()) }, SimBody { body: b, material: Some(SimMaterial::aluminum_6061()) }],
        fixtures: vec![SimFixture { id: 7, name: "Base".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body: a, face_id: 0 }] }],
        loads: vec![SimLoad {
            id: 8,
            name: "Push".into(),
            kind: SimLoadKind::Force {
                faces: vec![SimFaceRef { body: b, face_id: 3 }],
                direction: SimForceDirection::Vector { dir: [1.0, 0.0, 0.0] },
                magnitude_n: force_n,
            },
        }],
        contacts: vec![SimContact {
            id: 9,
            kind: SimContactKind::Bonded,
            faces_a: vec![SimFaceRef { body: a, face_id: 1 }],
            faces_b: vec![SimFaceRef { body: b, face_id: 2 }],
            auto_detected: true,
        }],
        ..Default::default()
    }
}

fn with_sim(def: SimulationDef) -> DocumentState {
    let mut sim = tab(SIM, "Simulation 1", vec![]);
    sim.kind = StudioTabKind::Simulation;
    sim.simulation = Some(def);
    state(vec![tab(1, "Part Studio 1", vec![fillet(10, "Fillet 1", 1.0)]), sim])
}

fn sim_def(s: &DocumentState) -> Option<SimulationDef> {
    s.tabs.iter().find(|t| t.id == SIM).and_then(|t| t.simulation.clone())
}

#[test]
fn simulation_study_survives_write_read_and_commit() {
    let v = Vault::open_in_memory().unwrap();
    let st = with_sim(study(250.0));
    let back = v.read_tree(&v.write_state(&st).unwrap()).unwrap();
    let t = back.tabs.iter().find(|t| t.id == SIM).unwrap();
    assert_eq!(t.kind, StudioTabKind::Simulation);
    assert_eq!(t.simulation, Some(study(250.0)));
    assert_eq!(back.tabs.iter().find(|t| t.id == 1).unwrap().simulation, None);

    let c = v.commit_state("d", "main", None, &st, meta("a@x", "study"), false).unwrap();
    assert_eq!(sim_def(&v.state_at(&c.hash).unwrap()), Some(study(250.0)));
}

#[test]
fn simulation_study_merges_with_the_tab_meta() {
    let b = with_sim(study(250.0));
    let t = b.clone();
    let s = with_sim(study(400.0));
    let r = merge_states(Some(&b), &t, &s, &[]);
    assert!(r.resolved_conflicts.is_empty());
    assert_eq!(sim_def(&r.state), Some(study(400.0)), "clean one-sided edit applied");

    let t2 = with_sim(study(300.0));
    let r = merge_states(Some(&b), &t2, &s, &[(MergeItemKey::TabMeta { tab_id: SIM }, MergeSide::Target)]);
    assert_eq!(r.resolved_conflicts.len(), 1, "both sides edited the study");
    assert_eq!(sim_def(&r.state), Some(study(300.0)));
}
