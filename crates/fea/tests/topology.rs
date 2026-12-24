//! SIMP topology optimisation on a cantilever: converges, compliance keeps
//! decreasing, the volume fraction is met, kept faces stay solid, and invalid studies or a
//! cancel flag stop it.

mod common;

use std::sync::atomic::AtomicBool;

use common::{XMAX, XMIN, ZMAX, block};
use inventia_fea::{
    Body, FaceRef, FeaError, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel, TopologySettings,
    mesh_body, optimize_topology, optimize_topology_cancellable, solve_static,
};

/// 60 x 20 x 4 mm plate clamped at x = 0, 100 N down at the free end (x = 60).
fn cantilever() -> StaticModel {
    let mesh = mesh_body(&block(60.0, 20.0, 4.0), &MeshSettings { element_size_mm: Some(2.5), quadratic: false, refinements: vec![] }).unwrap();
    StaticModel {
        bodies: vec![Body { mesh, material: Material::steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: XMIN }] }],
        loads: vec![Load::Force { faces: vec![FaceRef { body: 0, face_id: XMAX }], direction: ForceDirection::Vector([0.0, -1.0, 0.0]), magnitude_n: 100.0 }],
        contacts: vec![],
        contact_tolerance_mm: 0.01,
    }
}

#[test]
fn cantilever_converges_with_decreasing_compliance() {
    let model = cantilever();
    let settings = TopologySettings::new(0, 0.4);
    let mut seen = 0;
    let r = optimize_topology_cancellable(&model, &settings, &AtomicBool::new(false), &mut |_| seen += 1).unwrap();
    let c: Vec<f64> = r.history.iter().map(|h| h.compliance_nmm).collect();
    eprintln!("{} iterations, compliance {:.3} -> {:.3} N mm", c.len(), c[0], c[c.len() - 1]);
    assert_eq!(seen, r.history.len(), "progress after every analysed design");
    assert!(r.converged, "change {} after {} iterations", r.history.last().unwrap().change, r.history.len());

    // Compliance decreases at every update and ends well below the uniform start.
    for w in c.windows(2) {
        assert!(w[1] < w[0], "compliance rose: {c:?}");
    }
    assert!(c[c.len() - 1] < 0.6 * c[0], "{c:?}");

    // Volume: designable elements at the target fraction.
    let mesh = &model.bodies[0].mesh;
    let last = r.history.last().unwrap();
    assert!((last.volume_fraction - 0.4).abs() < 0.01, "{}", last.volume_fraction);
    let (mut free_v, mut free_m) = (0.0, 0.0);
    for e in 0..mesh.tets.len() {
        if !r.kept_elements[e] {
            free_v += mesh.element_volume(e);
            free_m += mesh.element_volume(e) * r.element_density[e];
        }
    }
    assert!((free_m / free_v - last.volume_fraction).abs() < 1e-9);

    // Density field: in [0, 1], kept elements solid.
    assert_eq!(r.element_density.len(), mesh.tets.len());
    assert_eq!(r.node_density.len(), mesh.nodes.len());
    assert!(r.element_density.iter().chain(&r.node_density).all(|d| (0.0..=1.0).contains(d)));
    let fixed: Vec<u32> = mesh.boundary.iter().filter(|b| b.face_id == XMIN || b.face_id == XMAX).map(|b| b.element).collect();
    assert!(!fixed.is_empty() && fixed.iter().all(|&e| r.kept_elements[e as usize] && r.element_density[e as usize] == 1.0));
    // Material has moved: a good part of the design space is void and a part (beyond the
    // kept elements) solid. A plain density filter leaves grey transitions (no projection yet).
    let free: Vec<usize> = (0..mesh.tets.len()).filter(|&e| !r.kept_elements[e]).collect();
    let share = |f: &dyn Fn(f64) -> bool| free.iter().filter(|&&e| f(r.element_density[e])).count() as f64 / free.len() as f64;
    let (void, solid) = (share(&|d| d < 0.1), share(&|d| d > 0.9));
    eprintln!("void {void:.3}, solid {solid:.3}");
    assert!(void > 0.25 && solid > 0.1, "void {void}, solid {solid}");

    // The final analysis is the stiffer design: its tip moves less than a uniform 40 % plate,
    // and more than the full solid plate.
    let solid = solve_static(&model).unwrap();
    assert!(r.analysis.max_displacement_mm > solid.max_displacement_mm);
    assert!(r.analysis.max_displacement_mm < solid.max_displacement_mm / 0.4f64.powi(3));
}

#[test]
fn keep_out_faces_stay_solid() {
    let model = cantilever();
    let mut settings = TopologySettings::new(0, 0.3);
    settings.keep_faces = vec![ZMAX];
    settings.max_iterations = 3;
    let r = optimize_topology(&model, &settings).unwrap();
    assert_eq!(r.history.len(), 3);
    assert!(!r.converged);
    let mesh = &model.bodies[0].mesh;
    for b in mesh.boundary.iter().filter(|b| b.face_id == ZMAX) {
        assert!(r.kept_elements[b.element as usize]);
        assert_eq!(r.element_density[b.element as usize], 1.0);
    }
}

#[test]
fn invalid_studies_and_cancel() {
    let model = cantilever();
    let bad = |s: TopologySettings, m: &StaticModel| matches!(optimize_topology(m, &s), Err(FeaError::InvalidInput(_)));
    assert!(bad(TopologySettings::new(1, 0.4), &model), "no such body");
    assert!(bad(TopologySettings::new(0, 0.0), &model), "volume fraction 0");
    assert!(bad(TopologySettings::new(0, 1.5), &model), "volume fraction > 1");
    assert!(bad(TopologySettings { keep_faces: vec![999], ..TopologySettings::new(0, 0.4) }, &model), "unknown face");
    let mut gravity = cantilever();
    gravity.loads.push(Load::Gravity { acceleration_mm_s2: [0.0, 0.0, -9810.0] });
    assert!(bad(TopologySettings::new(0, 0.4), &gravity), "gravity is design dependent");
    let mut unloaded = cantilever();
    unloaded.loads.clear();
    assert!(bad(TopologySettings::new(0, 0.4), &unloaded), "no loads");

    let cancelled = optimize_topology_cancellable(&model, &TopologySettings::new(0, 0.4), &AtomicBool::new(true), &mut |_| {});
    assert_eq!(cancelled, Err(FeaError::Cancelled));
}
