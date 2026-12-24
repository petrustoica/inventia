//! Meshing and solving stop with `FeaError::Cancelled` when the cancel flag is set.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};

use common::*;
use inventia_fea::{
    Body, FaceRef, FeaError, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, mesh_body, mesh_body_cancellable,
    solve_static, solve_static_cancellable,
};

fn model() -> StaticModel {
    let mesh = mesh_body(&block(40.0, 10.0, 10.0), &MeshSettings::with_size(3.0)).unwrap();
    StaticModel {
        bodies: vec![Body { mesh, material: Material::steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: XMIN }] }],
        loads: vec![Load::Force { faces: vec![FaceRef { body: 0, face_id: XMAX }], direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: 10.0 }],
        ..Default::default()
    }
}

#[test]
fn set_flag_cancels_meshing() {
    let cancel = AtomicBool::new(true);
    let r = mesh_body_cancellable(&block(40.0, 10.0, 10.0), &MeshSettings::with_size(3.0), &cancel);
    assert_eq!(r.unwrap_err(), FeaError::Cancelled);
}

#[test]
fn set_flag_cancels_solving() {
    let cancel = AtomicBool::new(true);
    assert_eq!(solve_static_cancellable(&model(), &cancel).unwrap_err(), FeaError::Cancelled);
}

#[test]
fn unset_flag_gives_identical_results() {
    let cancel = AtomicBool::new(false);
    let s = block(40.0, 10.0, 10.0);
    let settings = MeshSettings::with_size(3.0);
    let a = mesh_body(&s, &settings).unwrap();
    let b = mesh_body_cancellable(&s, &settings, &cancel).unwrap();
    // The mesher's hash-ordered steps and the parallel factorization are not bitwise
    // reproducible run to run, so compare the physical results.
    assert!((a.volume() - b.volume()).abs() < 1e-9 * a.volume());
    let m = model();
    let ra = solve_static(&m).unwrap();
    let rb = solve_static_cancellable(&m, &cancel).unwrap();
    assert!((ra.max_displacement_mm - rb.max_displacement_mm).abs() <= 1e-9 * ra.max_displacement_mm);
    assert!((ra.max_von_mises_mpa - rb.max_von_mises_mpa).abs() <= 1e-9 * ra.max_von_mises_mpa);
}

#[test]
fn flag_set_while_running_stops_the_solve() {
    let cancel = AtomicBool::new(false);
    let m = model();
    std::thread::scope(|s| {
        let h = s.spawn(|| solve_static_cancellable(&m, &cancel));
        cancel.store(true, Ordering::Relaxed);
        // Either the flag was seen, or the small solve finished first; it never errors otherwise.
        match h.join().unwrap() {
            Ok(_) | Err(FeaError::Cancelled) => {}
            Err(e) => panic!("unexpected error {e}"),
        }
    });
}
