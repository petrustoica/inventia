//! Linear static solver against analytic answers.

#![allow(clippy::needless_range_loop)]

mod common;

use common::*;
use inventia_fea::{
    Body, FaceRef, FeaError, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, StaticResult, SurfaceMesh, TetMesh,
    mesh_body, solve_static,
};

fn body(s: &SurfaceMesh, size: f64) -> Body {
    Body { mesh: mesh_body(s, &MeshSettings::with_size(size)).unwrap(), material: Material::steel() }
}

fn face(face_id: u64) -> Vec<FaceRef> {
    vec![FaceRef { body: 0, face_id }]
}

fn fixture(kind: FixtureKind, face_id: u64) -> Fixture {
    Fixture { kind, faces: face(face_id) }
}

/// Mean displacement of the nodes of a face.
fn face_mean(m: &TetMesh, r: &StaticResult, face_id: u64) -> [f64; 3] {
    let nodes = m.face_nodes(face_id);
    let mut s = [0.0; 3];
    for &n in &nodes {
        for k in 0..3 {
            s[k] += r.bodies[0].displacements_mm[n as usize][k];
        }
    }
    s.map(|v| v / nodes.len() as f64)
}

#[test]
fn cantilever_tip_deflection_matches_euler_bernoulli() {
    let (l, b, h) = (200.0, 10.0, 10.0);
    let force = 100.0;
    let model = StaticModel {
        bodies: vec![body(&block(l, b, h), 2.5)],
        fixtures: vec![fixture(FixtureKind::Fixed, XMIN)],
        loads: vec![Load::Force { faces: face(XMAX), direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: force }],
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let r = solve_static(&model).unwrap();
    let e = Material::steel().youngs_modulus_mpa;
    let i = b * h * h * h / 12.0;
    let exact = force * l * l * l / (3.0 * e * i);
    let tip = -face_mean(&model.bodies[0].mesh, &r, XMAX)[2];
    let err = (tip - exact).abs() / exact;
    println!("cantilever: {} dof, {:?}, tip {tip:.5} mm vs {exact:.5} mm ({:.2} %)", r.dof_count, t.elapsed(), 100.0 * err);
    assert!(err < 0.03, "tip {tip} vs Euler-Bernoulli {exact}");
    // Bending stress M z / I away from the clamp's local disturbance (element centroids, so
    // compare against the beam theory value at each centroid).
    let moment = force * (l - 50.0);
    let mesh = &model.bodies[0].mesh;
    let ratios: Vec<f64> = (0..mesh.tets.len())
        .filter_map(|e| {
            let c = mesh.tets[e].iter().fold([0.0; 3], |a, &n| {
                let p = mesh.nodes[n as usize];
                [a[0] + p[0] / 4.0, a[1] + p[1] / 4.0, a[2] + p[2] / 4.0]
            });
            let z = c[2] - h / 2.0;
            ((c[0] - 50.0).abs() < 5.0 && z.abs() > 2.0).then(|| r.bodies[0].element_stress_mpa[e][0] / (moment * z / i))
        })
        .collect();
    let mean = ratios.iter().sum::<f64>() / ratios.len() as f64;
    assert!((mean - 1.0).abs() < 0.03, "bending stress / beam theory = {mean}");
    assert!(r.bodies[0].safety_factor.is_some());
}

#[test]
fn uniaxial_bar_stress_is_force_over_area() {
    let (l, a) = (100.0, 10.0);
    let force = 1000.0;
    // Symmetry rollers on three faces: an exactly uniaxial state, no clamp disturbance.
    let model = StaticModel {
        bodies: vec![body(&block(l, a, a), 3.0)],
        fixtures: vec![fixture(FixtureKind::Roller, XMIN), fixture(FixtureKind::Roller, YMIN), fixture(FixtureKind::Roller, ZMIN)],
        loads: vec![Load::Force { faces: face(XMAX), direction: ForceDirection::Vector([1.0, 0.0, 0.0]), magnitude_n: force }],
        ..Default::default()
    };
    let r = solve_static(&model).unwrap();
    let sigma = force / (a * a);
    let res = &r.bodies[0];
    for (s, vm) in res.element_stress_mpa.iter().zip(&res.element_von_mises_mpa) {
        assert!((s[0] - sigma).abs() < 0.01 * sigma, "sigma_xx {} vs {sigma}", s[0]);
        assert!((vm - sigma).abs() < 0.01 * sigma, "von Mises {vm}");
    }
    let stretch = face_mean(&model.bodies[0].mesh, &r, XMAX)[0];
    let exact = force * l / (Material::steel().youngs_modulus_mpa * a * a);
    assert!((stretch - exact).abs() < 0.01 * exact, "elongation {stretch} vs {exact}");
    assert!((res.max_von_mises_mpa - sigma).abs() < 0.01 * sigma);
    assert!((res.safety_factor.unwrap() - 235.0 / sigma).abs() < 0.03 * 235.0 / sigma);
    // The three rollers carry the load.
    assert!((r.total_reaction_n[0] + force).abs() < 1e-6 * force);
}

#[test]
fn pressure_force_and_gravity_give_the_expected_reaction() {
    let s = block(50.0, 20.0, 10.0);
    let b = body(&s, 4.0);
    let fixed = vec![fixture(FixtureKind::Fixed, ZMIN)];
    let solve = |loads: Vec<Load>| solve_static(&StaticModel { bodies: vec![b.clone()], fixtures: fixed.clone(), loads, ..Default::default() }).unwrap();

    // 2 MPa pushing on the 50 x 20 top: 2000 N down, reaction 2000 N up.
    let r = solve(vec![Load::Pressure { faces: face(ZMAX), pressure_mpa: 2.0 }]);
    assert!((r.total_reaction_n[2] - 2000.0).abs() < 1e-6 * 2000.0, "{:?}", r.total_reaction_n);
    assert!(r.total_reaction_n[0].abs() < 1e-6 && r.total_reaction_n[1].abs() < 1e-6);
    assert!(face_mean(&b.mesh, &r, ZMAX)[2] < 0.0, "pressure pushes into the body");

    // A normal force on the +X face: 300 N in -X.
    let r = solve(vec![Load::Force { faces: face(XMAX), direction: ForceDirection::Normal, magnitude_n: 300.0 }]);
    assert!((r.total_reaction_n[0] - 300.0).abs() < 1e-6 * 300.0, "{:?}", r.total_reaction_n);

    // Gravity: rho V g.
    let g = 9806.65;
    let r = solve(vec![Load::Gravity { acceleration_mm_s2: [0.0, 0.0, -g] }]);
    let weight = Material::steel().density_t_mm3 * 50.0 * 20.0 * 10.0 * g;
    assert!((r.total_reaction_n[2] - weight).abs() < 1e-6 * weight, "{:?} vs {weight}", r.total_reaction_n);
    assert_eq!(r.fixture_reactions_n.len(), 1);
}

#[test]
fn fixed_prescribed_and_roller_fixtures_behave_as_specified() {
    let s = block(50.0, 20.0, 10.0);
    let b = body(&s, 4.0);
    let mesh = &b.mesh;

    // Fixed + prescribed axial stretch with free lateral components.
    let d = 0.01;
    let r = solve_static(&StaticModel {
        bodies: vec![b.clone()],
        fixtures: vec![fixture(FixtureKind::Fixed, XMIN), fixture(FixtureKind::PrescribedDisplacement { displacement_mm: [Some(d), None, None] }, XMAX)],
        loads: vec![],
        ..Default::default()
    })
    .unwrap();
    let u = &r.bodies[0].displacements_mm;
    for n in mesh.face_nodes(XMIN) {
        assert_eq!(u[n as usize], [0.0; 3]);
    }
    let mut lateral: f64 = 0.0;
    for n in mesh.face_nodes(XMAX) {
        assert!((u[n as usize][0] - d).abs() < 1e-12);
        lateral = lateral.max(u[n as usize][1].abs()).max(u[n as usize][2].abs());
    }
    assert!(lateral > 1e-4 * d, "free components follow the Poisson contraction");
    // Stretching 0.01 mm over 50 mm needs a pull on +X and a push on -X.
    assert!(r.fixture_reactions_n[1][0] > 0.0 && r.fixture_reactions_n[0][0] < 0.0);

    // Rollers: zero normal displacement, free sliding.
    let r = solve_static(&StaticModel {
        bodies: vec![b.clone()],
        fixtures: vec![fixture(FixtureKind::Roller, ZMIN), fixture(FixtureKind::Roller, XMIN), fixture(FixtureKind::Roller, YMIN)],
        loads: vec![Load::Pressure { faces: face(ZMAX), pressure_mpa: 5.0 }],
        ..Default::default()
    })
    .unwrap();
    let u = &r.bodies[0].displacements_mm;
    let scale = r.max_displacement_mm;
    let mut slide: f64 = 0.0;
    for n in mesh.face_nodes(ZMIN) {
        assert!(u[n as usize][2].abs() < 1e-5 * scale, "normal displacement on the roller");
        slide = slide.max(u[n as usize][0].abs());
    }
    assert!(slide > 0.1 * scale, "the Poisson expansion slides along the roller");
}

#[test]
fn pinned_hole_holds_radially_and_lets_the_part_rotate() {
    let (cx, cy) = (30.0, 15.0);
    let s = plate_with_hole(60.0, 30.0, 6.0, 5.0, 32);
    let b = body(&s, 2.5);
    let push = Load::Force { faces: face(XMAX), direction: ForceDirection::Vector([0.0, 1.0, 0.0]), magnitude_n: 200.0 };
    // A pin alone leaves the rotation about its axis free.
    let err = solve_static(&StaticModel { bodies: vec![b.clone()], fixtures: vec![fixture(FixtureKind::Pinned, HOLE)], loads: vec![push.clone()], ..Default::default() }).unwrap_err();
    match err {
        FeaError::UnderConstrained(msg) => assert!(msg.contains("rotation about Z"), "{msg}"),
        other => panic!("{other:?}"),
    }
    // Pin + roller on the far end: the plate turns about the pin.
    let r = solve_static(&StaticModel {
        bodies: vec![b.clone()],
        fixtures: vec![fixture(FixtureKind::Pinned, HOLE), fixture(FixtureKind::Roller, XMAX)],
        loads: vec![Load::Force { faces: face(YMAX), direction: ForceDirection::Vector([1.0, 0.0, 0.0]), magnitude_n: 200.0 }],
        ..Default::default()
    })
    .unwrap();
    let u = &r.bodies[0].displacements_mm;
    let scale = r.max_displacement_mm;
    let mut tangential: f64 = 0.0;
    for n in b.mesh.face_nodes(HOLE) {
        let p = b.mesh.nodes[n as usize];
        let radial = [p[0] - cx, p[1] - cy];
        let len = (radial[0] * radial[0] + radial[1] * radial[1]).sqrt();
        let (rx, ry) = (radial[0] / len, radial[1] / len);
        let d = u[n as usize];
        assert!((d[0] * rx + d[1] * ry).abs() < 1e-5 * scale, "radial displacement on the pin");
        assert!(d[2].abs() < 1e-5 * scale, "axial displacement on the pin");
        tangential = tangential.max((-d[0] * ry + d[1] * rx).abs());
    }
    assert!(scale > 0.0 && tangential > 1e-3 * scale, "tangential {tangential} vs {scale}");
}

#[test]
fn under_constrained_models_report_a_clear_error() {
    let s = block(20.0, 10.0, 10.0);
    let b = body(&s, 4.0);
    let load = Load::Pressure { faces: face(ZMAX), pressure_mpa: 1.0 };
    let solve = |fixtures: Vec<Fixture>| solve_static(&StaticModel { bodies: vec![b.clone()], fixtures, loads: vec![load.clone()], ..Default::default() });
    for fixtures in [vec![], vec![fixture(FixtureKind::Roller, ZMIN)], vec![fixture(FixtureKind::PrescribedDisplacement { displacement_mm: [None, None, Some(0.0)] }, ZMIN)]] {
        match solve(fixtures) {
            Err(FeaError::UnderConstrained(msg)) => assert!(msg.contains("body 0 can move freely"), "{msg}"),
            other => panic!("expected an under-constrained error, got {other:?}"),
        }
    }
    let msg = solve(vec![fixture(FixtureKind::Roller, ZMIN)]).unwrap_err().to_string();
    assert!(msg.contains("translation along X") && msg.contains("translation along Y") && msg.contains("rotation about Z"), "{msg}");
    // Invalid input is refused, not solved.
    let mut bad = b.clone();
    bad.material.poisson_ratio = 0.5;
    assert!(matches!(
        solve_static(&StaticModel { bodies: vec![bad], fixtures: vec![fixture(FixtureKind::Fixed, ZMIN)], loads: vec![], ..Default::default() }),
        Err(FeaError::InvalidInput(_))
    ));
    assert!(matches!(solve(vec![fixture(FixtureKind::Fixed, 99)]), Err(FeaError::InvalidInput(_))));
}

#[test]
fn a_hundred_thousand_dof_model_solves_quickly() {
    let t = std::time::Instant::now();
    let model = StaticModel {
        bodies: vec![body(&block(200.0, 20.0, 10.0), 2.4)],
        fixtures: vec![fixture(FixtureKind::Fixed, XMIN)],
        loads: vec![Load::Force { faces: face(XMAX), direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: 100.0 }],
        ..Default::default()
    };
    let meshed = t.elapsed();
    let r = solve_static(&model).unwrap();
    let solved = t.elapsed() - meshed;
    println!("{} dof: mesh {meshed:?}, solve {solved:?}", r.dof_count);
    assert!(r.dof_count > 90_000, "{} dof", r.dof_count);
    assert!(solved.as_secs_f64() < 30.0, "solve took {solved:?}");
}
