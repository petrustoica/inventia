//! A 20 x 60 mm cylinder (faceted like the kernel tessellation, 0.25 rad
//! angular deflection) meshes with even, well-shaped elements, and a compression study on it
//! gives an axisymmetric result.

mod common;

use common::*;
use inventia_fea::{Body, FaceRef, Fixture, FixtureKind, Load, Material, MeshSettings, StaticModel, SurfaceMesh, TET_EDGES, TET_FACES, TetMesh, mesh_body, solve_static};

/// The side face id of [`common::cylinder`].
const SIDE: u64 = 10;
/// The side face id in the kernel tessellation (end faces 18614 at x = 0, 16628 at x = 60).
const KERNEL_SIDE: u64 = 17483;
const KERNEL_X0: u64 = 18614;
const KERNEL_X60: u64 = 16628;

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn len(a: [f64; 3]) -> f64 {
    dot(a, a).sqrt()
}

/// The kernel's tessellation of a 20 x 60 mm cylinder along X (`OcctKernel::default()`, f32
/// positions, per-face vertices, 51 side facets): `v x y z` / `f a b c face_id` lines.
fn kernel_cylinder() -> SurfaceMesh {
    let text = include_str!("data/kernel_cylinder_d20_l60.txt");
    let mut s = SurfaceMesh::new();
    for line in text.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        match w.first() {
            Some(&"v") => s.positions.push([w[1], w[2], w[3]].map(|x| x.parse::<f32>().unwrap() as f64)),
            Some(&"f") => {
                s.triangles.push([w[1], w[2], w[3]].map(|x| x.parse().unwrap()));
                s.face_ids.push(w[4].parse().unwrap());
            }
            _ => {}
        }
    }
    s
}

/// The cylinder with its axis along X (as in the reported study) instead of Z.
fn along_x(s: &SurfaceMesh) -> SurfaceMesh {
    let mut out = s.clone();
    for p in &mut out.positions {
        *p = [p[2], p[0], p[1]];
    }
    out
}

/// Smallest dihedral angle of a tetrahedron, degrees.
fn min_dihedral_deg(p: [[f64; 3]; 4]) -> f64 {
    // Outward-ish face normals (sign does not matter for the interior angle below).
    let normals: Vec<[f64; 3]> = TET_FACES.iter().map(|f| cross(sub(p[f[1]], p[f[0]]), sub(p[f[2]], p[f[0]]))).collect();
    let mut best = 180.0f64;
    for i in 0..4 {
        for j in (i + 1)..4 {
            let (a, b) = (normals[i], normals[j]);
            let c = (dot(a, b) / (len(a) * len(b))).clamp(-1.0, 1.0);
            // Both normals outward: the interior dihedral is pi - angle between them.
            best = best.min(180.0 - c.acos().to_degrees());
        }
    }
    best
}

/// Longest edge squared * sqrt(3) / (4 area): 1 for an equilateral triangle.
fn aspect(p: [[f64; 3]; 3]) -> f64 {
    let l = (0..3).map(|k| len(sub(p[(k + 1) % 3], p[k]))).fold(0.0, f64::max);
    let area = 0.5 * len(cross(sub(p[1], p[0]), sub(p[2], p[0])));
    l * l * 3f64.sqrt() / (4.0 * area)
}

fn check_quality(name: &str, m: &TetMesh, h: f64, side: u64) {
    let mut worst_edge = (f64::INFINITY, 0.0f64);
    let mut worst_dihedral = 180.0f64;
    for (e, t) in m.tets.iter().enumerate() {
        let p = t.map(|i| m.nodes[i as usize]);
        assert!(m.element_volume(e) > 0.0, "{name}: element {e} is inverted");
        for [i, j] in TET_EDGES {
            let l = len(sub(p[i], p[j]));
            worst_edge = (worst_edge.0.min(l), worst_edge.1.max(l));
        }
        worst_dihedral = worst_dihedral.min(min_dihedral_deg(p));
    }
    let worst_aspect = m.boundary.iter().filter(|b| b.face_id == side).map(|b| aspect(b.corners.map(|i| m.nodes[i as usize]))).fold(0.0, f64::max);
    eprintln!("{name}: edges {:.3}..{:.3} (h {h}), min dihedral {worst_dihedral:.2} deg, side aspect {worst_aspect:.2}", worst_edge.0, worst_edge.1);
    assert!(worst_edge.0 >= 0.3 * h && worst_edge.1 <= 3.0 * h, "{name}: element edges {:?} outside [0.3h, 3h], h = {h}", worst_edge);
    assert!(worst_dihedral >= 5.0, "{name}: min dihedral angle {worst_dihedral} deg");
    assert!(worst_aspect < 4.0, "{name}: side triangle aspect ratio {worst_aspect}");
}

#[test]
fn cylinder_elements_are_even_and_well_shaped() {
    let h = 2.0;
    let k = kernel_cylinder();
    check_quality("kernel tessellation", &mesh_body(&k, &MeshSettings::with_size(h)).unwrap(), h, KERNEL_SIDE);
    for segments in [26, 48] {
        let s = cylinder(10.0, 60.0, segments);
        check_quality(&format!("{segments} segments"), &mesh_body(&s, &MeshSettings::with_size(h)).unwrap(), h, SIDE);
        let s = along_x(&s);
        check_quality(&format!("{segments} segments along X"), &mesh_body(&s, &MeshSettings::with_size(h)).unwrap(), h, SIDE);
    }
}


/// Nodal von Mises interpolated at `p` with the element's shape functions (10-node:
/// `L(2L - 1)` at corners, `4 Li Lj` at mid-edge nodes), as the result display does.
fn von_mises_at(m: &TetMesh, node_vm: &[f64], p: [f64; 3]) -> f64 {
    for (e, t) in m.tets.iter().enumerate() {
        let x = t.map(|i| m.nodes[i as usize]);
        let vol = |a: [f64; 3], b: [f64; 3], c: [f64; 3], d: [f64; 3]| dot(sub(b, a), cross(sub(c, a), sub(d, a)));
        let v = vol(x[0], x[1], x[2], x[3]);
        let w = [vol(p, x[1], x[2], x[3]) / v, vol(x[0], p, x[2], x[3]) / v, vol(x[0], x[1], p, x[3]) / v, vol(x[0], x[1], x[2], p) / v];
        if w.iter().all(|&wi| wi >= -1e-9) {
            let Some(mids) = m.mid_nodes.get(e) else { return (0..4).map(|k| w[k] * node_vm[t[k] as usize]).sum() };
            let corners: f64 = (0..4).map(|k| w[k] * (2.0 * w[k] - 1.0) * node_vm[t[k] as usize]).sum();
            let edges: f64 = TET_EDGES.iter().enumerate().map(|(k, [i, j])| 4.0 * w[*i] * w[*j] * node_vm[mids[k] as usize]).sum();
            return corners + edges;
        }
    }
    panic!("{p:?} is outside the mesh");
}

/// Element size of the compression study (coarse, for test speed).
const H_SOLVE: f64 = 3.0;

#[test]
fn compressed_cylinder_result_is_axisymmetric() {
    let s = kernel_cylinder();
    let mesh = mesh_body(&s, &MeshSettings::with_size(H_SOLVE)).unwrap();
    let pressure = 10.0;
    let model = StaticModel {
        bodies: vec![Body { mesh, material: Material::steel() }],
        fixtures: vec![Fixture { kind: FixtureKind::Fixed, faces: vec![FaceRef { body: 0, face_id: KERNEL_X0 }] }],
        loads: vec![Load::Pressure { faces: vec![FaceRef { body: 0, face_id: KERNEL_X60 }], pressure_mpa: pressure }],
        ..Default::default()
    };
    let r = solve_static(&model).unwrap();
    let (m, res) = (&model.bodies[0].mesh, &r.bodies[0]);

    // Von Mises at points rotated by 90 / 180 / 270 degrees about the axis agree. Sampled from
    // one element size off the clamped face on: closer, the clamped rim is a stress singularity
    // and the values depend on the local mesh (see the crate README).
    let mut worst = 0.0f64;
    for x in [H_SOLVE, 5.0, 8.0, 15.0, 30.0, 50.0] {
        for radius in [3.0, 6.0, 8.5, 9.5, 9.95] {
            let vm: Vec<f64> = (0..4)
                .map(|k| {
                    let a = 0.3 + k as f64 * std::f64::consts::FRAC_PI_2;
                    von_mises_at(m, &res.node_von_mises_mpa, [x, radius * a.cos(), radius * a.sin()])
                })
                .collect();
            let mean = vm.iter().sum::<f64>() / 4.0;
            let dev = vm.iter().map(|v| (v - mean).abs() / mean).fold(0.0, f64::max);
            worst = worst.max(dev);
        }
    }
    assert!(worst < 0.05, "von Mises differs by {:.1} % between rotated sample points", 100.0 * worst);

    // Mean axial stress away from the ends is F / A.
    let force = pressure * m.face_area(KERNEL_X60);
    let area = m.face_area(KERNEL_X0);
    let (mut sum, mut vol) = (0.0, 0.0);
    for (e, t) in m.tets.iter().enumerate() {
        let cx = t.iter().map(|&i| m.nodes[i as usize][0]).sum::<f64>() / 4.0;
        if (20.0..40.0).contains(&cx) {
            let v = m.element_volume(e);
            sum += res.element_stress_mpa[e][0] * v;
            vol += v;
        }
    }
    let mean_axial = sum / vol;
    assert!((mean_axial + force / area).abs() < 0.02 * force / area, "mean axial stress {mean_axial} vs -F/A {}", -force / area);
}
