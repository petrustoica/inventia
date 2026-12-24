//! Curved faces with an exact surface are meshed on that surface (curved TET10).

mod common;

use std::f64::consts::PI;

use common::cylinder;
use inventia_fea::{Body, FaceRef, FaceSurface, Fixture, FixtureKind, Load, Material, MeshSettings, StaticModel, mesh_body, solve_static};

const R: f64 = 10.0;
const H: f64 = 30.0;
/// The kernel's tessellation of a full circle at 0.25 rad.
const SEGMENTS: usize = 26;

fn exact_cylinder() -> inventia_fea::SurfaceMesh {
    let mut s = cylinder(R, H, SEGMENTS);
    s.face_surfaces.insert(10, FaceSurface::Cylinder { origin: [0.0; 3], axis: [0.0, 0.0, 1.0], radius_mm: R });
    s.face_surfaces.insert(1, FaceSurface::Plane { origin: [0.0; 3], normal: [0.0, 0.0, -1.0] });
    s.face_surfaces.insert(2, FaceSurface::Plane { origin: [0.0, 0.0, H], normal: [0.0, 0.0, 1.0] });
    s
}

#[test]
fn cylinder_mesh_has_the_exact_volume_and_its_wall_nodes_lie_on_the_cylinder() {
    let exact = PI * R * R * H;
    let faceted = cylinder(R, H, SEGMENTS);
    let flat = mesh_body(&faceted, &MeshSettings::default()).unwrap();
    let flat_err = (flat.volume() - exact).abs() / exact;
    let s = exact_cylinder();
    let m = mesh_body(&s, &MeshSettings::default()).unwrap();
    let err = (m.volume() - exact).abs() / exact;
    println!("volume error: faceted {:.3} %, exact surface {:.4} % ({} elements)", 100.0 * flat_err, 100.0 * err, m.element_count());
    assert!(flat_err > 0.005, "the faceted mesh is the polygon prism ({flat_err})");
    assert!(err < 0.005, "volume {} vs exact {exact}", m.volume());
    for e in 0..m.element_count() {
        assert!(m.element_volume(e) > 0.0, "element {e} inverted");
    }
    let wall = m.face_nodes(10);
    assert!(wall.len() > 100);
    let mut worst: f64 = 0.0;
    for &n in &wall {
        let p = m.nodes[n as usize];
        worst = worst.max(((p[0] * p[0] + p[1] * p[1]).sqrt() - R).abs());
    }
    println!("wall nodes: {} , worst distance from the cylinder {worst:.2e} mm", wall.len());
    assert!(worst < 1e-6, "wall node {worst} mm off the cylinder");
    for f in [1, 2] {
        let z = if f == 1 { 0.0 } else { H };
        assert!(m.face_nodes(f).iter().all(|&n| (m.nodes[n as usize][2] - z).abs() < 1e-9));
    }
    // The curved face's area is the cylinder's.
    let area = m.face_area(10);
    assert!((area - 2.0 * PI * R * H).abs() < 0.005 * 2.0 * PI * R * H, "wall area {area}");
}

#[test]
fn curved_cylinder_under_axial_load_gives_f_over_a() {
    let s = exact_cylinder();
    let m = mesh_body(&s, &MeshSettings::with_size(4.0)).unwrap();
    let model = StaticModel {
        bodies: vec![Body { mesh: m, material: Material::steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: 1 }] }],
        loads: vec![Load::Pressure { faces: vec![FaceRef { body: 0, face_id: 2 }], pressure_mpa: 10.0 }],
        ..Default::default()
    };
    let r = solve_static(&model).unwrap();
    // Uniaxial compression away from the clamped bottom: sigma_zz = -10 MPa.
    let mesh = &model.bodies[0].mesh;
    let mut n = 0;
    let mut sum = 0.0;
    for (e, t) in mesh.tets.iter().enumerate() {
        let zc: f64 = t.iter().map(|&i| mesh.nodes[i as usize][2]).sum::<f64>() / 4.0;
        if zc > 0.6 * H {
            sum += r.bodies[0].element_stress_mpa[e][2];
            n += 1;
        }
    }
    let mean = sum / n as f64;
    println!("mean sigma_zz in the top part {mean:.4} MPa");
    assert!((mean + 10.0).abs() < 0.1, "sigma_zz {mean}");
    // Total reaction balances the pressure on the exact top area.
    let total = r.total_reaction_n[2];
    assert!((total - 10.0 * PI * R * R).abs() < 0.005 * 10.0 * PI * R * R, "reaction {total}");
}
