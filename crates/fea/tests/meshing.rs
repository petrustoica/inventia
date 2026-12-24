//! Tetrahedral meshing of closed B-Rep surface triangulations.

mod common;

use std::collections::{BTreeSet, HashMap};

use common::*;
use inventia_fea::{ElementOrder, FaceRefinement, FeaError, MeshSettings, SurfaceMesh, TET_EDGES, TET_FACES, TetMesh, mesh_body};

fn sorted(mut v: [u32; 3]) -> [u32; 3] {
    v.sort_unstable();
    v
}

/// Validity and conformity checks every mesh must pass.
fn check_mesh(m: &TetMesh, surface: &SurfaceMesh) {
    // No inverted, flat or sliver elements (quality 1 = regular, 0 = flat).
    for e in 0..m.tets.len() {
        let v = m.element_volume(e);
        assert!(v > 0.0, "element {e} volume {v}");
        assert!(m.element_quality(e) > 0.1, "element {e} quality {}", m.element_quality(e));
    }
    // Conforming: every element face is shared by exactly two elements, or it is a boundary face.
    let mut faces: HashMap<[u32; 3], u32> = HashMap::new();
    for t in &m.tets {
        for f in TET_FACES {
            *faces.entry(sorted([t[f[0]], t[f[1]], t[f[2]]])).or_default() += 1;
        }
    }
    assert!(faces.values().all(|&c| c == 1 || c == 2));
    let open = faces.values().filter(|c| **c == 1).count();
    assert_eq!(open, m.boundary.len(), "every open face is a tagged boundary face");
    for b in &m.boundary {
        assert_eq!(faces[&sorted(b.corners)], 1);
        let t = m.tets[b.element as usize];
        let f = TET_FACES[b.local_face as usize];
        assert_eq!([t[f[0]], t[f[1]], t[f[2]]], b.corners, "boundary corners in outward element-face order");
    }
    // Every boundary face carries a face id of the input, and per-face areas are preserved.
    let input_ids: BTreeSet<u64> = surface.face_ids.iter().copied().collect();
    let mesh_ids: BTreeSet<u64> = m.face_ids().into_iter().collect();
    assert_eq!(input_ids, mesh_ids);
    for id in &input_ids {
        let (a, b) = (surface.face_area(*id), m.face_area(*id));
        assert!((a - b).abs() <= 1e-6 * a, "face {id}: area {b} vs {a}");
    }
    // Quadratic: mid-edge nodes are shared midpoints.
    if m.order == ElementOrder::Quadratic {
        assert_eq!(m.mid_nodes.len(), m.tets.len());
        let mut mids: HashMap<(u32, u32), u32> = HashMap::new();
        for (t, mn) in m.tets.iter().zip(&m.mid_nodes) {
            for (k, [i, j]) in TET_EDGES.iter().enumerate() {
                let (a, b) = (t[*i].min(t[*j]), t[*i].max(t[*j]));
                assert_eq!(*mids.entry((a, b)).or_insert(mn[k]), mn[k], "mid-edge node shared");
                let (pa, pb, pm) = (m.nodes[a as usize], m.nodes[b as usize], m.nodes[mn[k] as usize]);
                for c in 0..3 {
                    assert!((pm[c] - 0.5 * (pa[c] + pb[c])).abs() < 1e-9);
                }
            }
        }
        assert_eq!(m.nodes.len(), m.corner_node_count + mids.len());
        assert!(m.boundary.iter().all(|b| b.mids.is_some()));
    }
}

fn median_edge(m: &TetMesh) -> f64 {
    let mut l: Vec<f64> = m
        .tets
        .iter()
        .flat_map(|t| {
            TET_EDGES.map(|[i, j]| {
                let (a, b) = (m.nodes[t[i] as usize], m.nodes[t[j] as usize]);
                ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
            })
        })
        .collect();
    l.sort_by(f64::total_cmp);
    l[l.len() / 2]
}

#[test]
fn block_mesh_is_valid_conforming_and_tagged() {
    let s = block(100.0, 20.0, 10.0);
    let m = mesh_body(&s, &MeshSettings::with_size(2.5)).unwrap();
    assert_eq!(m.order, ElementOrder::Quadratic, "TET10 by default");
    check_mesh(&m, &s);
    let v = m.volume();
    assert!((v - 20_000.0).abs() <= 0.005 * 20_000.0, "volume {v}");
    // Face-tagged nodes lie on their faces: fixtures and loads can find them.
    let on = |face: u64, axis: usize, value: f64| {
        let nodes = m.face_nodes(face);
        assert!(!nodes.is_empty());
        assert!(nodes.iter().all(|&n| (m.nodes[n as usize][axis] - value).abs() < 1e-9), "face {face}");
    };
    on(XMIN, 0, 0.0);
    on(XMAX, 0, 100.0);
    on(YMIN, 1, 0.0);
    on(YMAX, 1, 20.0);
    on(ZMIN, 2, 0.0);
    on(ZMAX, 2, 10.0);
    // And every node on such a plane is tagged with it.
    let on_xmax = (0..m.nodes.len()).filter(|&n| (m.nodes[n][0] - 100.0).abs() < 1e-9).count();
    assert_eq!(on_xmax, m.face_nodes(XMAX).len());
    // Display triangles: four per quadratic face, all tagged.
    assert_eq!(m.display_triangles().len(), 4 * m.boundary.len());
}

#[test]
fn plate_with_hole_mesh_is_valid_and_keeps_the_volume() {
    let (r, t) = (10.0, 10.0);
    let s = plate_with_hole(100.0, 60.0, t, r, 64);
    let m = mesh_body(&s, &MeshSettings::with_size(3.0)).unwrap();
    check_mesh(&m, &s);
    let exact = 100.0 * 60.0 * t - std::f64::consts::PI * r * r * t;
    let v = m.volume();
    assert!((v - exact).abs() <= 0.005 * exact, "volume {v} vs exact {exact}");
    // Hole nodes are on the (polygonal) hole wall.
    let sag = r * (1.0 - (std::f64::consts::PI / 64.0).cos());
    for n in m.face_nodes(HOLE) {
        let p = m.nodes[n as usize];
        let d = ((p[0] - 50.0).powi(2) + (p[1] - 30.0).powi(2)).sqrt();
        assert!(d <= r + 1e-9 && d >= r - sag - 1e-9, "hole node at radius {d}");
    }
}

#[test]
fn concave_and_curved_bodies_mesh_validly() {
    let s = l_bracket(8.0);
    let m = mesh_body(&s, &MeshSettings::with_size(2.0)).unwrap();
    check_mesh(&m, &s);
    assert!((m.volume() - s.volume()).abs() < 1e-6 * s.volume());

    let s = cylinder(10.0, 30.0, 48);
    let m = mesh_body(&s, &MeshSettings::with_size(3.0)).unwrap();
    check_mesh(&m, &s);
    assert!((m.volume() - s.volume()).abs() < 1e-6 * s.volume());
}

#[test]
fn element_size_controls_element_count() {
    let s = block(100.0, 20.0, 10.0);
    let coarse = mesh_body(&s, &MeshSettings::with_size(5.0)).unwrap();
    let fine = mesh_body(&s, &MeshSettings::with_size(2.5)).unwrap();
    check_mesh(&coarse, &s);
    let ratio = fine.element_count() as f64 / coarse.element_count() as f64;
    // Halving the size multiplies the count by about 2^3.
    assert!((5.0..12.0).contains(&ratio), "ratio {ratio}");
    // The typical edge length follows the setting.
    for (m, h) in [(&coarse, 5.0), (&fine, 2.5)] {
        let med = median_edge(m);
        assert!(med > 0.7 * h && med < 1.4 * h, "median edge {med} for size {h}");
    }
    // Automatic size and linear elements.
    let auto = mesh_body(&s, &MeshSettings { element_size_mm: None, quadratic: false, refinements: vec![] }).unwrap();
    assert_eq!(auto.order, ElementOrder::Linear);
    assert!(auto.mid_nodes.is_empty() && auto.nodes.len() == auto.corner_node_count);
    check_mesh(&auto, &s);
}

#[test]
fn face_refinement_makes_that_face_finer() {
    let s = block(100.0, 20.0, 10.0);
    let base = mesh_body(&s, &MeshSettings::with_size(5.0)).unwrap();
    let refined = mesh_body(
        &s,
        &MeshSettings { element_size_mm: Some(5.0), quadratic: true, refinements: vec![FaceRefinement { face_ids: vec![ZMAX], element_size_mm: 1.5 }] },
    )
    .unwrap();
    check_mesh(&refined, &s);
    let count = |m: &TetMesh, f: u64| m.boundary.iter().filter(|b| b.face_id == f).count();
    assert!(count(&refined, ZMAX) > 5 * count(&base, ZMAX));
    assert!(refined.element_count() > base.element_count());
}

#[test]
fn duplicated_vertices_are_welded_and_open_surfaces_rejected() {
    // Each face carries its own vertices (as a tessellator emits them): welded.
    let s = block(10.0, 10.0, 10.0);
    assert_eq!(s.positions.len(), 36);
    let m = mesh_body(&s, &MeshSettings::with_size(2.0)).unwrap();
    check_mesh(&m, &s);
    // Inward orientation is fixed up.
    let mut inv = s.clone();
    for t in &mut inv.triangles {
        t.swap(1, 2);
    }
    let m2 = mesh_body(&inv, &MeshSettings::with_size(2.0)).unwrap();
    assert!((m2.volume() - 1000.0).abs() < 1e-6);
    // An open box is refused with a clear error.
    let mut open = s.clone();
    open.triangles.truncate(10);
    open.face_ids.truncate(10);
    assert!(matches!(mesh_body(&open, &MeshSettings::with_size(2.0)), Err(FeaError::InvalidSurface(_))));
    assert!(matches!(mesh_body(&s, &MeshSettings::with_size(-1.0)), Err(FeaError::InvalidInput(_))));
}
