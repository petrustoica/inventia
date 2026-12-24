//! Simulation result display through the public `sim_render` API (CPU side; the GPU
//! pixel test lives in `gpu_render.rs`).

use inventia_math::{Aabb3, GpuMeshVertex, Vec3};
use inventia_protocol::{
    SimBody, SimBodyRef, SimBodyResult, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind,
    SimMaterial, SimulationDef, SimulationSource,
};
use inventia_render::{
    BuiltGpuGeometry, SIM_FIXTURE_COLOR, SIM_LOAD_COLOR, SIM_RESULT_FACE_ID, SimDisplay, SimGlyphParams, SimQuantity,
    auto_deformation_scale, build_sim_boundary_glyphs, build_sim_result_geometry, sim_colormap, sim_legend,
    sim_result_face_triangles, sim_results_bounds,
};

const BODY: SimBodyRef = SimBodyRef::Part { part_id: 1 };

/// Flat plate x in [-40, 40], y in [-20, 20] at z = 0 (outward normal +Z), 4 x 2 cells.
/// Von Mises rises linearly 0 -> 100 MPa along +X; displacement +Y rises 0 -> 30 mm along +X.
/// Faces: 1 = left half, 2 = right half. One element per surface triangle.
fn plate() -> SimBodyResult {
    let (nx, ny) = (5usize, 3usize);
    let mut b = SimBodyResult::empty(BODY);
    for j in 0..ny {
        for i in 0..nx {
            let x = -40.0 + 80.0 * i as f32 / (nx - 1) as f32;
            let y = -20.0 + 40.0 * j as f32 / (ny - 1) as f32;
            let t = (x + 40.0) / 80.0;
            b.node_positions_mm.push([x, y, 0.0]);
            b.node_displacements_mm.push([0.0, 30.0 * t, 0.0]);
            b.node_von_mises_mpa.push(100.0 * t);
        }
    }
    let id = |i: usize, j: usize| (j * nx + i) as u32;
    for j in 0..ny - 1 {
        for i in 0..nx - 1 {
            let face = if i < (nx - 1) / 2 { 1 } else { 2 };
            let cx = -40.0 + 80.0 * (i as f32 + 0.5) / (nx - 1) as f32;
            for tri in [[id(i, j), id(i + 1, j), id(i + 1, j + 1)], [id(i, j), id(i + 1, j + 1), id(i, j + 1)]] {
                b.surface_triangle_elements.push(b.element_von_mises_mpa.len() as u32);
                b.element_von_mises_mpa.push(100.0 * (cx + 40.0) / 80.0);
                b.surface_triangles.push(tri);
                b.surface_triangle_face_ids.push(face);
            }
        }
    }
    b.compute_extrema(235.0);
    assert!(b.is_consistent());
    b
}

fn study() -> SimulationDef {
    SimulationDef {
        source: Some(SimulationSource::PartStudio { tab_id: 1 }),
        bodies: vec![SimBody { body: BODY, material: Some(SimMaterial::steel()) }],
        fixtures: vec![SimFixture { id: 1, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![SimFaceRef { body: BODY, face_id: 1 }] }],
        loads: vec![SimLoad {
            id: 2,
            name: "Push".into(),
            kind: SimLoadKind::Force { faces: vec![SimFaceRef { body: BODY, face_id: 2 }], direction: SimForceDirection::Normal, magnitude_n: 100.0 },
        }],
        ..Default::default()
    }
}

fn close(a: [f32; 4], b: [f32; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5)
}

fn pos(v: &GpuMeshVertex) -> Vec3 {
    Vec3::new(v.pos_field[0], v.pos_field[1], v.pos_field[2])
}

#[test]
fn colormap_runs_blue_to_red_and_legend_ranges_follow_the_quantity() {
    assert!(close(sim_colormap(0.0), [0.0, 0.0, 1.0, 1.0]));
    assert!(close(sim_colormap(0.5), [0.0, 1.0, 0.0, 1.0]));
    assert!(close(sim_colormap(1.0), [1.0, 0.0, 0.0, 1.0]));
    assert!(close(sim_colormap(7.0), sim_colormap(1.0)) && close(sim_colormap(f32::NAN), sim_colormap(0.0)), "clamped");

    let bodies = [plate()];
    let vm = sim_legend(&bodies, SimQuantity::VonMises);
    assert_eq!((vm.min, vm.max, vm.unit()), (0.0, 100.0, "MPa"));
    let d = sim_legend(&bodies, SimQuantity::Displacement);
    assert_eq!((d.min, d.max, d.unit()), (0.0, 30.0, "mm"));
    let e = sim_legend(&bodies, SimQuantity::VonMisesElement);
    assert_eq!((e.min, e.max), (12.5, 87.5), "element values on the surface");
    assert!(close(vm.color_at(100.0), [1.0, 0.0, 0.0, 1.0]) && close(vm.color_at(0.0), [0.0, 0.0, 1.0, 1.0]));
    let ticks = vm.ticks(5);
    assert_eq!(ticks.len(), 5);
    assert_eq!((ticks[0].0, ticks[2].0, ticks[4].0), (0.0, 50.0, 100.0));
    let empty = sim_legend(&[], SimQuantity::VonMises);
    assert_eq!((empty.min, empty.max), (0.0, 0.0));
    assert_eq!(empty.normalized(5.0), 0.0, "empty range never divides by zero");
}

#[test]
fn result_mesh_is_colour_mapped_and_deformed_by_the_scale() {
    let bodies = [plate()];
    let n_tris = bodies[0].surface_triangles.len();
    let (geom, legend) = build_sim_result_geometry(&bodies, &SimDisplay::default());
    assert_eq!((legend.min, legend.max), (0.0, 100.0));
    assert_eq!(geom.opaque_verts.len(), 3 * n_tris);
    assert_eq!(geom.opaque_indices.len(), 3 * n_tris);
    assert!(geom.line_verts.is_empty(), "no mesh edges by default");
    for v in &geom.opaque_verts {
        assert_eq!(v.normal_face[3].to_bits(), SIM_RESULT_FACE_ID);
        assert!((v.normal_face[2] - 1.0).abs() < 1e-6, "outward +Z normal: {:?}", v.normal_face);
        let p = pos(v);
        assert_eq!(p.z, 0.0);
        assert!(close(v.color, sim_colormap((p.x + 40.0) / 80.0)), "colour follows the nodal stress at x = {}", p.x);
    }
    let left = geom.opaque_verts.iter().find(|v| v.pos_field[0] == -40.0).unwrap();
    let right = geom.opaque_verts.iter().find(|v| v.pos_field[0] == 40.0).unwrap();
    assert!(close(left.color, [0.0, 0.0, 1.0, 1.0]) && close(right.color, [1.0, 0.0, 0.0, 1.0]));

    // Fixed range: values above the range saturate red.
    let (geom, legend) = build_sim_result_geometry(&bodies, &SimDisplay { range: Some((0.0, 50.0)), ..Default::default() });
    assert_eq!((legend.min, legend.max), (0.0, 50.0));
    assert!(geom.opaque_verts.iter().filter(|v| v.pos_field[0] >= 0.0).all(|v| close(v.color, [1.0, 0.0, 0.0, 1.0])));

    // Deformed by 2x displacement, coloured by displacement, with mesh edges.
    let display = SimDisplay { quantity: SimQuantity::Displacement, deformation_scale: 2.0, range: None, show_mesh_edges: true };
    let (geom, legend) = build_sim_result_geometry(&bodies, &display);
    assert_eq!((legend.min, legend.max), (0.0, 30.0));
    let b = &bodies[0];
    for v in &geom.opaque_verts {
        let p = pos(v);
        let node = b.node_positions_mm.iter().position(|n| n[0] == p.x && (n[1] + 2.0 * 30.0 * (p.x + 40.0) / 80.0 - p.y).abs() < 1e-4);
        assert!(node.is_some(), "vertex {p:?} = node + 2 * displacement");
    }
    let bounds = sim_results_bounds(&bodies, 2.0).unwrap();
    assert!((bounds.max.y - 80.0).abs() < 1e-4 && (bounds.min.y + 20.0).abs() < 1e-4, "{bounds:?}");
    // 4 x 2 cells with diagonals: 5 * 2 + 4 * 3 grid edges + 8 diagonals, each one line.
    assert_eq!(geom.line_verts.len(), 2 * (10 + 12 + 8));

    // Element stress: one colour per triangle.
    let (geom, _) = build_sim_result_geometry(&bodies, &SimDisplay { quantity: SimQuantity::VonMisesElement, ..Default::default() });
    for tri in geom.opaque_verts.chunks(3) {
        assert!(close(tri[0].color, tri[1].color) && close(tri[1].color, tri[2].color));
    }

    // 5 % of the diagonal for the largest displacement.
    let diag = Vec3::new(80.0, 40.0, 0.0).length();
    assert!((auto_deformation_scale(&bodies) - 0.05 * diag / 30.0).abs() < 1e-4);
    assert_eq!(auto_deformation_scale(&[SimBodyResult::empty(BODY)]), 1.0);

    // Out-of-range indices are skipped, not a panic.
    let mut broken = plate();
    broken.surface_triangles[0] = [0, 1, 999];
    let (geom, _) = build_sim_result_geometry(&[broken], &SimDisplay::default());
    assert_eq!(geom.opaque_verts.len(), 3 * (n_tris - 1));
}

#[test]
fn fixture_and_load_glyphs_sit_on_their_faces() {
    let bodies = [plate()];
    let faces = sim_result_face_triangles(&bodies, 0.0);
    assert_eq!(faces(&SimFaceRef { body: BODY, face_id: 1 }).len(), 8);
    assert!(faces(&SimFaceRef { body: SimBodyRef::Part { part_id: 9 }, face_id: 1 }).is_empty());

    let params = SimGlyphParams { glyph_size_mm: 10.0, max_glyphs_per_face: 4, gravity_anchor: None };
    let g = build_sim_boundary_glyphs(&study(), &faces, &params);
    let fixture: Vec<Vec3> = g.line_verts.iter().filter(|v| v.color == SIM_FIXTURE_COLOR).map(|v| Vec3::new(v.pos_id[0], v.pos_id[1], v.pos_id[2])).collect();
    let load: Vec<Vec3> = g.line_verts.iter().filter(|v| v.color == SIM_LOAD_COLOR).map(|v| Vec3::new(v.pos_id[0], v.pos_id[1], v.pos_id[2])).collect();
    assert_eq!(fixture.len() + load.len(), g.line_verts.len());
    assert!(!fixture.is_empty() && !load.is_empty());
    // Anchors on the left half, outside the body (+Z side).
    assert!(fixture.iter().all(|p| p.x < 0.0 + 4.0 && p.z >= 0.0), "{fixture:?}");
    assert!(fixture.iter().any(|p| p.z > 5.0), "stem along the outward normal");
    // Push arrows on the right half: tails above, tips on the surface (z = 0).
    assert!(load.iter().all(|p| p.x > 0.0 && p.z >= -1e-6), "{load:?}");
    let shafts: Vec<(Vec3, Vec3)> = load.chunks(2).map(|c| (c[0], c[1])).filter(|(a, b)| (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6).collect();
    assert!(!shafts.is_empty() && shafts.iter().all(|(tail, tip)| (tail.z - 10.0).abs() < 1e-4 && tip.z.abs() < 1e-6), "{shafts:?}");
    // At most 4 glyph sites per face, at least one glyph size apart.
    assert!(shafts.len() <= 4);

    // Negative pressure pulls: arrows start on the surface and point away (+Z).
    let mut def = study();
    def.fixtures.clear();
    def.loads = vec![
        SimLoad { id: 3, name: "Suction".into(), kind: SimLoadKind::Pressure { faces: vec![SimFaceRef { body: BODY, face_id: 2 }], pressure_mpa: -0.2 } },
        SimLoad { id: 4, name: "Gravity".into(), kind: SimLoadKind::standard_gravity() },
    ];
    let anchor = Vec3::new(0.0, 0.0, 50.0);
    let g = build_sim_boundary_glyphs(&def, &faces, &SimGlyphParams { gravity_anchor: Some(anchor), ..params });
    let first_shaft = (g.line_verts[0].pos_id, g.line_verts[1].pos_id);
    assert!(first_shaft.0[2].abs() < 1e-6 && (first_shaft.1[2] - 10.0).abs() < 1e-4, "pull from the surface: {first_shaft:?}");
    assert_eq!(g.points.len(), 1, "gravity marker");
    let gravity_shaft = g.line_verts.chunks(2).find(|c| c[0].pos_id[..3] == anchor.to_array()).expect("gravity arrow from the anchor");
    assert!((gravity_shaft[1].pos_id[2] - 30.0).abs() < 1e-4, "2 glyph sizes down -Z");

    // Bounds-derived sizing.
    let p = SimGlyphParams::for_bounds(Aabb3 { min: Vec3::splat(-10.0), max: Vec3::splat(10.0) });
    assert!((p.glyph_size_mm - 0.06 * Vec3::splat(20.0).length()).abs() < 1e-4 && p.gravity_anchor == Some(Vec3::ZERO));
}

#[test]
fn append_rebases_indices_and_xray_ranges() {
    let bodies = [plate()];
    let (results, _) = build_sim_result_geometry(&bodies, &SimDisplay::default());
    let faces = sim_result_face_triangles(&bodies, 0.0);
    let glyphs = build_sim_boundary_glyphs(&study(), &faces, &SimGlyphParams { glyph_size_mm: 10.0, max_glyphs_per_face: 4, gravity_anchor: None });

    let mut overlay = BuiltGpuGeometry::default();
    overlay.line_verts.extend_from_slice(&glyphs.line_verts[..2]);
    overlay.xray_line_ranges.push(0..2);
    overlay.points.push(inventia_render::scene_builder::point_sprite([0.0; 3], 3.0, [1.0; 4]));
    overlay.xray_point_ranges.push(0..1);
    let mut merged = BuiltGpuGeometry::default();
    merged.append(&results);
    merged.append(&results);
    merged.append(&glyphs);
    merged.append(&overlay);
    let n = results.opaque_verts.len() as u32;
    assert_eq!(merged.opaque_verts.len() as u32, 2 * n);
    assert_eq!(merged.opaque_indices[results.opaque_indices.len()], results.opaque_indices[0] + n);
    assert!(merged.opaque_indices.iter().all(|&i| i < 2 * n));
    let gl = glyphs.line_verts.len() as u32;
    assert_eq!(merged.xray_line_ranges, vec![gl..gl + 2]);
    assert_eq!(merged.xray_point_ranges, vec![0..1]);
}

/// The hover value under the cursor. Nodal quantities interpolate the node values with
/// the barycentrics, element von Mises is constant per triangle, and both match the values
/// `build_sim_result_geometry` colours at the vertices.
#[test]
fn sim_value_at_interpolates_and_matches_the_coloured_vertices() {
    use inventia_render::sim_value_at;
    let bodies = [plate()];
    let body = &bodies[0];
    for q in [SimQuantity::VonMises, SimQuantity::VonMisesElement, SimQuantity::Displacement] {
        let display = SimDisplay { quantity: q, ..Default::default() };
        let (geom, legend) = build_sim_result_geometry(&bodies, &display);
        assert_eq!(geom.opaque_verts.len(), body.surface_triangles.len() * 3);
        for ti in 0..body.surface_triangles.len() {
            for k in 0..3 {
                let mut bary = [0.0f32; 3];
                bary[k] = 1.0;
                let v = sim_value_at(body, ti, bary, q).expect("value");
                let shown_t = geom.opaque_verts[ti * 3 + k].pos_field[3];
                assert!((legend.normalized(v) - shown_t).abs() < 1e-6, "{q:?} tri {ti} corner {k}: {v} vs t {shown_t}");
            }
            // Interior point: nodal = weighted node values, element = constant.
            let bary = [0.2, 0.5, 0.3];
            let tri = body.surface_triangles[ti];
            let v = sim_value_at(body, ti, bary, q).unwrap();
            let expected = match q {
                SimQuantity::VonMises => (0..3).map(|k| body.node_von_mises_mpa[tri[k] as usize] * bary[k]).sum::<f32>(),
                SimQuantity::Displacement => {
                    (0..3).map(|k| Vec3::from_array(body.node_displacements_mm[tri[k] as usize]).length() * bary[k]).sum::<f32>()
                }
                SimQuantity::VonMisesElement => body.element_von_mises_mpa[body.surface_triangle_elements[ti] as usize],
            };
            assert!((v - expected).abs() < 1e-4, "{q:?} tri {ti}: {v} vs {expected}");
            // Unnormalised weights give the same point.
            assert!((sim_value_at(body, ti, [0.4, 1.0, 0.6], q).unwrap() - v).abs() < 1e-4);
        }
    }
    // Von Mises rises 0 -> 100 MPa along +X: a point at x = 0 reads 50 MPa.
    let ti = body
        .surface_triangles
        .iter()
        .position(|t| t.iter().any(|&i| body.node_positions_mm[i as usize][0] == 0.0))
        .expect("triangle touching x = 0");
    let k = body.surface_triangles[ti].iter().position(|&i| body.node_positions_mm[i as usize][0] == 0.0).unwrap();
    let mut bary = [0.0; 3];
    bary[k] = 1.0;
    assert!((sim_value_at(body, ti, bary, SimQuantity::VonMises).unwrap() - 50.0).abs() < 1e-4);
    assert_eq!(sim_value_at(body, body.surface_triangles.len(), [1.0, 0.0, 0.0], SimQuantity::VonMises), None, "out of range");
    assert_eq!(sim_value_at(body, 0, [0.0; 3], SimQuantity::VonMises), None, "degenerate weights");
}

/// The mesh preview (before solving) as neutral faces plus element edges.
#[test]
fn mesh_preview_builds_neutral_faces_and_element_edges() {
    use inventia_protocol::{SimBodyMesh, SimMeshPreview};
    use inventia_render::{SIM_MESH_EDGE_COLOR, SIM_MESH_PREVIEW_COLOR, build_sim_mesh_preview_geometry};
    // One tetrahedron: 4 boundary triangles (outward), 6 element edges; a bad triangle / edge.
    let body = SimBodyMesh {
        body: BODY,
        node_positions_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 10.0]],
        display_triangles: vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3], [0, 1, 9]],
        element_edges: vec![[0, 1], [0, 2], [0, 3], [1, 2], [1, 3], [2, 3], [3, 9]],
        element_count: 1,
        node_count: 4,
    };
    let preview = SimMeshPreview { bodies: vec![body], mesh_ms: 1.0 };
    let geom = build_sim_mesh_preview_geometry(&preview);
    assert_eq!(geom.opaque_verts.len(), 12, "4 valid triangles, the out-of-range one skipped");
    assert_eq!(geom.opaque_indices.len(), 12);
    assert!(geom.opaque_verts.iter().all(|v| close(v.color, SIM_MESH_PREVIEW_COLOR)), "neutral colour");
    assert!(geom.opaque_verts.iter().all(|v| v.normal_face[3].to_bits() == SIM_RESULT_FACE_ID), "lit, section-clipped id");
    // Flat normals point out of the tetrahedron (away from its centroid).
    let centroid = Vec3::splat(2.5);
    for tri in geom.opaque_verts.chunks(3) {
        let c = (pos(&tri[0]) + pos(&tri[1]) + pos(&tri[2])) / 3.0;
        let n = Vec3::new(tri[0].normal_face[0], tri[0].normal_face[1], tri[0].normal_face[2]);
        assert!(n.dot(c - centroid) > 0.0, "outward normal");
    }
    assert_eq!(geom.line_verts.len(), 12, "6 element edges as lines");
    assert!(geom.line_verts.iter().all(|v| close(v.color, SIM_MESH_EDGE_COLOR)));
    assert!(geom.xray_line_ranges.is_empty(), "edges are depth-tested");
    let b = Aabb3::from_points(geom.opaque_verts.iter().map(pos));
    assert_eq!((b.min, b.max), (Vec3::ZERO, Vec3::splat(10.0)), "undeformed node positions");
}
