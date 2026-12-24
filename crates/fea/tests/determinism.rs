//! The mesher is deterministic. Every `std` `HashMap` gets a fresh random
//! seed (`RandomState::new`), so meshing the same body repeatedly in one process exercises
//! different hash seeds each time.

mod common;

use common::*;
use inventia_fea::{MeshSettings, SurfaceMesh, TetMesh, mesh_body};

fn fingerprint(m: &TetMesh) -> (Vec<[u64; 3]>, Vec<[u32; 4]>, Vec<[u32; 6]>, Vec<([u32; 3], u64)>) {
    (
        m.nodes.iter().map(|p| p.map(f64::to_bits)).collect(),
        m.tets.clone(),
        m.mid_nodes.clone(),
        m.boundary.iter().map(|b| (b.corners, b.face_id)).collect(),
    )
}

fn assert_deterministic(name: &str, s: &SurfaceMesh, h: f64) {
    let first = fingerprint(&mesh_body(s, &MeshSettings::with_size(h)).unwrap());
    for run in 1..20 {
        let again = fingerprint(&mesh_body(s, &MeshSettings::with_size(h)).unwrap());
        assert!(again.0.len() == first.0.len() && again.1.len() == first.1.len(), "{name}: run {run} has a different node or element count");
        assert!(again == first, "{name}: run {run} gave different nodes or elements");
    }
}

#[test]
fn meshing_the_same_body_twenty_times_gives_identical_meshes() {
    assert_deterministic("block", &block(100.0, 10.0, 10.0), 5.0);
    assert_deterministic("cylinder", &cylinder(10.0, 30.0, 32), 4.0);
    assert_deterministic("plate with hole", &plate_with_hole(40.0, 30.0, 5.0, 6.0, 24), 3.0);
}
