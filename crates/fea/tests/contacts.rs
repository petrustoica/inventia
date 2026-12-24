//! Contacts between bodies.

#![allow(clippy::needless_range_loop)]

mod common;

use common::*;
use inventia_fea::{
    Body, Contact, ContactKind, DetectedContact, FaceRef, FeaError, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings, StaticModel,
    StaticResult, SurfaceMesh, detect_contacts, mesh_body, solve_static,
};

/// Face ids of the upper block of a stack.
const TOP: u64 = 10;

fn body(s: &SurfaceMesh, size: f64) -> Body {
    Body { mesh: mesh_body(s, &MeshSettings::with_size(size)).unwrap(), material: Material::steel() }
}

fn f(body: usize, face_id: u64) -> FaceRef {
    FaceRef { body, face_id }
}

/// Mean displacement of the nodes of a body's face.
fn face_mean(model: &StaticModel, r: &StaticResult, body: usize, face_id: u64) -> [f64; 3] {
    let nodes = model.bodies[body].mesh.face_nodes(face_id);
    let mut s = [0.0; 3];
    for &n in &nodes {
        for k in 0..3 {
            s[k] += r.bodies[body].displacements_mm[n as usize][k];
        }
    }
    s.map(|v| v / nodes.len() as f64)
}

/// Lower block `0..100 x 0..10 x 0..10`, upper block on top of it `z = 10..20`.
fn stack() -> (SurfaceMesh, SurfaceMesh) {
    (block_at([0.0, 0.0, 0.0], [100.0, 10.0, 10.0], 0), block_at([0.0, 0.0, 10.0], [100.0, 10.0, 20.0], TOP))
}

#[test]
fn bonded_stack_with_non_matching_meshes_behaves_like_one_block() {
    let load_n = 200.0;
    // One 100 x 10 x 20 cantilever.
    let single = StaticModel {
        bodies: vec![body(&block(100.0, 10.0, 20.0), 2.5)],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![f(0, XMIN)] }],
        loads: vec![Load::Force { faces: vec![f(0, XMAX)], direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: load_n }],
        ..Default::default()
    };
    let rs = solve_static(&single).unwrap();
    let tip_single = -face_mean(&single, &rs, 0, XMAX)[2];

    // The same beam as two bonded blocks with different element sizes (non-matching nodes).
    let (lower, upper) = stack();
    let model = StaticModel {
        bodies: vec![body(&lower, 2.5), body(&upper, 3.3)],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![f(0, XMIN), f(1, TOP + XMIN)] }],
        loads: vec![Load::Force { faces: vec![f(0, XMAX), f(1, TOP + XMAX)], direction: ForceDirection::Vector([0.0, 0.0, -1.0]), magnitude_n: load_n }],
        contacts: vec![Contact { kind: ContactKind::Bonded, faces_a: vec![f(0, ZMAX)], faces_b: vec![f(1, TOP + ZMIN)] }],
        ..Default::default()
    };
    let shared = model.bodies[0].mesh.face_nodes(ZMAX).iter().filter(|&&n| {
        let p = model.bodies[0].mesh.nodes[n as usize];
        model.bodies[1].mesh.nodes.iter().any(|q| (p[0] - q[0]).abs() + (p[1] - q[1]).abs() + (p[2] - q[2]).abs() < 1e-9)
    }).count();
    assert!(shared < model.bodies[0].mesh.face_nodes(ZMAX).len() / 2, "the interface meshes do not match");
    let r = solve_static(&model).unwrap();
    let tip_lower = -face_mean(&model, &r, 0, XMAX)[2];
    let tip_upper = -face_mean(&model, &r, 1, TOP + XMAX)[2];
    let tip = 0.5 * (tip_lower + tip_upper);
    let err = (tip - tip_single).abs() / tip_single;
    println!("bonded stack tip {tip:.5} mm vs single block {tip_single:.5} mm ({:.2} %)", 100.0 * err);
    assert!(err < 0.02, "stack {tip} vs single {tip_single}");
    assert!((tip_lower - tip_upper).abs() < 0.01 * tip, "bonded bodies move together");
    // Results: per-node displacements, per-element von Mises, maxima and safety factor.
    for (b, res) in model.bodies.iter().zip(&r.bodies) {
        assert_eq!(res.displacements_mm.len(), b.mesh.nodes.len());
        assert_eq!(res.node_von_mises_mpa.len(), b.mesh.nodes.len());
        assert_eq!(res.element_von_mises_mpa.len(), b.mesh.tets.len());
        assert!(res.max_von_mises_mpa > 0.0);
        assert!((res.safety_factor.unwrap() - 235.0 / res.max_von_mises_mpa).abs() < 1e-9);
    }
    let max_vm = r.bodies.iter().map(|b| b.max_von_mises_mpa).fold(0.0, f64::max);
    assert_eq!(r.max_von_mises_mpa, max_vm);
    assert!((r.min_safety_factor.unwrap() - 235.0 / max_vm).abs() < 1e-9);
    assert!((r.max_displacement_mm - r.bodies.iter().map(|b| b.max_displacement_mm).fold(0.0, f64::max)).abs() < 1e-15);
}

#[test]
fn detection_finds_touching_face_pairs_within_the_tolerance() {
    let (lower, upper) = stack();
    let far = block_at([0.0, 50.0, 0.0], [10.0, 60.0, 10.0], 20);
    let found = detect_contacts(&[lower.clone(), upper.clone(), far], 0.01);
    assert_eq!(found, vec![DetectedContact { body_a: 0, face_a: ZMAX, body_b: 1, face_b: TOP + ZMIN }]);

    // A gap below the tolerance still counts, a larger one does not.
    let near = block_at([0.0, 0.0, 10.005], [100.0, 10.0, 20.0], TOP);
    assert_eq!(detect_contacts(&[lower.clone(), near], 0.01).len(), 1);
    let apart = block_at([0.0, 0.0, 10.1], [100.0, 10.0, 20.0], TOP);
    assert!(detect_contacts(&[lower.clone(), apart], 0.01).is_empty());

    // Partial overlap of large faces, and side-by-side blocks touching on their side faces.
    let shifted = block_at([60.0, 2.0, 10.0], [160.0, 30.0, 20.0], TOP);
    assert_eq!(detect_contacts(&[lower.clone(), shifted], 0.01), vec![DetectedContact { body_a: 0, face_a: ZMAX, body_b: 1, face_b: TOP + ZMIN }]);
    let beside = block_at([100.0, 0.0, 0.0], [120.0, 10.0, 10.0], TOP);
    assert_eq!(detect_contacts(&[lower, beside], 0.01), vec![DetectedContact { body_a: 0, face_a: XMAX, body_b: 1, face_b: TOP + XMIN }]);
}

#[test]
fn no_separation_contact_slides_tangentially_but_transfers_pressure() {
    let (lower, upper) = stack();
    let slide = 0.05;
    let model = |kind: ContactKind| StaticModel {
        bodies: vec![body(&lower, 3.0), body(&upper, 4.0)],
        fixtures: vec![
            Fixture { kind: FixtureKind::Fixed, faces: vec![f(0, ZMIN)] },
            // The top face of the upper block is dragged along X; Z stays free.
            Fixture { kind: FixtureKind::PrescribedDisplacement { displacement_mm: [Some(slide), Some(0.0), None] }, faces: vec![f(1, TOP + ZMAX)] },
        ],
        loads: vec![Load::Pressure { faces: vec![f(1, TOP + ZMAX)], pressure_mpa: 1.0 }],
        contacts: vec![Contact { kind, faces_a: vec![f(0, ZMAX)], faces_b: vec![f(1, TOP + ZMIN)] }],
        ..Default::default()
    };
    let frictionless = model(ContactKind::NoSeparation);
    let r = solve_static(&frictionless).unwrap();
    // The upper block slides as a whole; the lower one is not dragged along.
    for d in &r.bodies[1].displacements_mm {
        assert!((d[0] - slide).abs() < 0.01 * slide, "upper block u_x {}", d[0]);
    }
    let lower_drag = r.bodies[0].displacements_mm.iter().map(|d| d[0].abs()).fold(0.0, f64::max);
    assert!(lower_drag < 0.01 * slide, "lower block dragged {lower_drag}");
    // The pressure still goes through the contact: the lower block is compressed, the faces
    // stay together.
    let lower_top = face_mean(&frictionless, &r, 0, ZMAX)[2];
    let upper_bottom = face_mean(&frictionless, &r, 1, TOP + ZMIN)[2];
    assert!(lower_top < 0.0, "lower block compressed");
    assert!((upper_bottom - lower_top).abs() < 0.01 * lower_top.abs(), "no gap, no penetration: {upper_bottom} vs {lower_top}");
    assert!((r.total_reaction_n[2] - 1000.0).abs() < 1e-3 * 1000.0, "{:?}", r.total_reaction_n);

    // Bonded, the same drag shears the lower block.
    let bonded = model(ContactKind::Bonded);
    let rb = solve_static(&bonded).unwrap();
    let dragged = face_mean(&bonded, &rb, 0, ZMAX)[0];
    assert!(dragged > 0.1 * slide, "bonded lower block top moves {dragged}");

    // Without the drag fixture nothing holds the upper block tangentially.
    let mut loose = model(ContactKind::NoSeparation);
    loose.fixtures.truncate(1);
    match solve_static(&loose) {
        Err(FeaError::UnderConstrained(msg)) => assert!(msg.contains("body 1"), "{msg}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn invalid_contacts_are_refused() {
    let (lower, upper) = stack();
    let bodies = vec![body(&lower, 4.0), body(&upper, 4.0)];
    let fixtures = vec![Fixture { kind: FixtureKind::Fixed, faces: vec![f(0, ZMIN)] }];
    let with = |c: Contact| StaticModel { bodies: bodies.clone(), fixtures: fixtures.clone(), contacts: vec![c], ..Default::default() };
    // Both sides on one body.
    let same = with(Contact { kind: ContactKind::Bonded, faces_a: vec![f(0, ZMAX)], faces_b: vec![f(0, ZMIN)] });
    assert!(matches!(solve_static(&same), Err(FeaError::InvalidInput(_))));
    // Faces that do not touch.
    let apart = with(Contact { kind: ContactKind::Bonded, faces_a: vec![f(0, ZMIN)], faces_b: vec![f(1, TOP + ZMAX)] });
    assert!(matches!(solve_static(&apart), Err(FeaError::InvalidInput(_))));
}

/// Two 10 mm cubes, the lower one fixed at its bottom, the upper one driven at its top by a
/// prescribed displacement `dz`, joined by a frictionless (separating) contact.
fn pressed_or_pulled(dz: f64) -> (StaticModel, StaticResult) {
    let lower = block_at([0.0, 0.0, 0.0], [10.0, 10.0, 10.0], 0);
    let upper = block_at([0.0, 0.0, 10.0], [10.0, 10.0, 20.0], TOP);
    let model = StaticModel {
        bodies: vec![body(&lower, 2.5), body(&upper, 3.0)],
        fixtures: vec![
            Fixture { kind: FixtureKind::Fixed, faces: vec![f(0, ZMIN)] },
            Fixture { kind: FixtureKind::PrescribedDisplacement { displacement_mm: [Some(0.0), Some(0.0), Some(dz)] }, faces: vec![f(1, TOP + ZMAX)] },
        ],
        contacts: vec![Contact { kind: ContactKind::Frictionless, faces_a: vec![f(0, ZMAX)], faces_b: vec![f(1, TOP + ZMIN)] }],
        ..Default::default()
    };
    let r = solve_static(&model).unwrap();
    (model, r)
}

#[test]
fn frictionless_contact_transfers_compression_and_separates_in_tension() {
    let d = 0.01;
    let (pm, pressed) = pressed_or_pulled(-d);
    let (lm, pulled) = pressed_or_pulled(d);
    // Pressed: the load goes through the contact into the lower block's fixture.
    let base = pressed.fixture_reactions_n[0][2];
    let top = pressed.fixture_reactions_n[1][2];
    println!("pressed: base reaction {base:.1} N, top reaction {top:.1} N");
    // Two 10 mm steel cubes in series, 0.01 mm: about E A d / (2 L) = 10500 N (a little more:
    // the clamped ends stiffen).
    assert!(base > 10_000.0 && base < 12_000.0, "compression reaches the base ({base} N)");
    assert!((base + top).abs() < 1e-3 * base, "equilibrium {base} vs {top}");
    let lower_top = face_mean(&pm, &pressed, 0, ZMAX)[2];
    assert!(lower_top < -0.1 * d, "the lower block is compressed ({lower_top})");
    // Pulled: the faces separate; nothing reaches the lower block.
    let base = pulled.fixture_reactions_n[0];
    let top = pulled.fixture_reactions_n[1];
    println!("pulled: base reaction {base:?} N, top reaction {top:?} N");
    assert!(base.iter().chain(&top).all(|v| v.abs() < 1e-6), "no contact force in tension");
    assert!(pulled.bodies[0].max_displacement_mm < 1e-9, "the lower block stays put");
    let gap = face_mean(&lm, &pulled, 1, TOP + ZMIN)[2];
    assert!((gap - d).abs() < 1e-9, "the upper block lifts off rigidly ({gap})");
}
