//! The solver runs element work and the factorization on the rayon pool it is called
//! from; results match a one-thread pool and repeat exactly.

mod common;

use common::*;
use inventia_fea::{Body, FaceRef, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, StaticResult, mesh_body, solve_static};

fn model() -> StaticModel {
    let mesh = mesh_body(&block(60.0, 10.0, 10.0), &MeshSettings::with_size(2.0)).unwrap();
    StaticModel {
        bodies: vec![Body { mesh, material: Material::steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: XMIN }] }],
        loads: vec![
            Load::Force { faces: vec![FaceRef { body: 0, face_id: XMAX }], direction: ForceDirection::Vector([0.0, 0.3, -1.0]), magnitude_n: 500.0 },
            Load::Gravity { acceleration_mm_s2: [0.0, 0.0, -9810.0] },
        ],
        ..Default::default()
    }
}

fn solve_on(threads: usize, m: &StaticModel) -> StaticResult {
    rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap().install(|| solve_static(m).unwrap())
}

fn max_rel(a: &[f64], b: &[f64]) -> f64 {
    let scale = a.iter().fold(0.0f64, |m, v| m.max(v.abs())).max(1e-300);
    a.iter().zip(b).fold(0.0f64, |m, (x, y)| m.max((x - y).abs() / scale))
}

fn flat(r: &StaticResult) -> (Vec<f64>, Vec<f64>) {
    let b = &r.bodies[0];
    (b.displacements_mm.iter().flatten().copied().collect(), b.element_stress_mpa.iter().flatten().chain(&b.node_von_mises_mpa).copied().collect())
}

#[test]
fn multi_threaded_solve_matches_single_threaded_and_is_deterministic() {
    let m = model();
    let one = solve_on(1, &m);
    let many = solve_on(4, &m);
    let again = solve_on(4, &m);
    let (u1, s1) = flat(&one);
    let (un, sn) = flat(&many);
    let (du, ds) = (max_rel(&u1, &un), max_rel(&s1, &sn));
    println!("{} DOF: 1 vs 4 threads, displacement {du:.2e}, stress {ds:.2e} (relative to the maxima)", one.dof_count);
    assert!(du < 1e-9 && ds < 1e-9, "displacement {du}, stress {ds}");
    assert!(max_rel(&one.total_reaction_n, &many.total_reaction_n) < 1e-9);
    assert_eq!(many, again, "the same thread count gives bit-identical results");
}
