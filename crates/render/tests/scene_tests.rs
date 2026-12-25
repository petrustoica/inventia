use inventia_math::{
    DVec2, DVec3, DatumPlane, DimensionKind, PlaneFrame3, SketchConstraint, SketchCurve,
    SketchRegion,
};
use inventia_protocol::datum::apply_datum_display;
use inventia_protocol::{
    BRepSceneMesh, DatumKind, EdgePolyline, PartBody, PlaneCreationMode, PlaneData, RegionRef, SketchData,
    SketchPlaneRef,
};
use inventia_render::{
    SketchOverlayInput, build_dynamic_overlay, pick_custom_plane,
    pick_sketch_region_3d,
};

#[test]
fn test_preview_mesh_rendering_cut_and_add() {
    let pm = BRepSceneMesh {
        positions_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 3],
        indices: vec![0, 1, 2],
        edges: vec![EdgePolyline {
            edge_id: 99,
            part_id: 0,
            local_edge_index: 0,
            points_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0]],
        }],
        ..Default::default()
    };

    // Test New/Add preview
    let overlay_add = SketchOverlayInput {
        preview_mesh: Some(&pm),
        preview_is_cut: false,
        ..Default::default()
    };
    let geom_add = build_dynamic_overlay(&[], &overlay_add, None);
    assert_eq!(geom_add.alpha_verts.len(), 3);
    assert_eq!(geom_add.alpha_indices.len(), 3);
    // Translucent cyan/gold: [0.20, 0.78, 0.95, 0.42]
    assert!((geom_add.alpha_verts[0].color[0] - 0.20).abs() < 1e-3);
    assert!((geom_add.alpha_verts[0].color[1] - 0.78).abs() < 1e-3);

    // Test Remove/Cut preview
    let overlay_cut = SketchOverlayInput {
        preview_mesh: Some(&pm),
        preview_is_cut: true,
        ..Default::default()
    };
    let geom_cut = build_dynamic_overlay(&[], &overlay_cut, None);
    // Translucent coral-red: [0.96, 0.32, 0.28, 0.45]
    assert!((geom_cut.alpha_verts[0].color[0] - 0.96).abs() < 1e-3);
    assert!((geom_cut.alpha_verts[0].color[1] - 0.32).abs() < 1e-3);
}

#[test]
fn test_custom_planes_rendering_and_picking() {
    let p1 = PlaneData {
        id: 10,
        name: "Plane 1".to_string(),
        mode: PlaneCreationMode::default(),
        base: SketchPlaneRef::Datum(DatumPlane::Top),
        offset_mm: 35.0,
        offset_expr: None,
        tilt_u_deg: 0.0,
        tilt_v_deg: 0.0,
        frame: PlaneFrame3::from_origin_normal(DVec3::new(0.0, 0.0, 35.0), DVec3::Z),
        visible: true,
        display_size_mm: None,
    };
    let p2 = PlaneData {
        id: 20,
        name: "Plane 2 (hidden)".to_string(),
        mode: PlaneCreationMode::default(),
        base: SketchPlaneRef::Datum(DatumPlane::Top),
        offset_mm: 50.0,
        offset_expr: None,
        tilt_u_deg: 0.0,
        tilt_v_deg: 0.0,
        frame: PlaneFrame3::from_origin_normal(DVec3::new(0.0, 0.0, 50.0), DVec3::Z),
        visible: false,
        display_size_mm: None,
    };

    let custom_planes: [&PlaneData; 2] = [&p1, &p2];
    let overlay = SketchOverlayInput {
        custom_planes: &custom_planes,
        hovered_custom_plane: Some(10),
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);
    // Only p1 is visible: 4 alpha verts, 6 indices (2 triangles), 8 line verts (4 border lines)
    assert_eq!(geom.alpha_verts.len(), 4);
    assert_eq!(geom.alpha_indices.len(), 6);

    // Picking: ray from (0, 0, 100) down (-Z) should hit p1 at t = 65
    let hit = pick_custom_plane(&custom_planes, DVec3::new(0.0, 0.0, 100.0), DVec3::NEG_Z);
    assert_eq!(hit, Some((10, 65.0)));

    // Hidden plane p2 should not be hit
    let hit_hidden = pick_custom_plane(&[&p2], DVec3::new(0.0, 0.0, 100.0), DVec3::NEG_Z);
    assert_eq!(hit_hidden, None);
}

#[test]
fn test_sketch_regions_rendering_and_picking() {
    let mut sketch = SketchData::new(1, "S1".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![
        DVec2::new(0.0, 0.0),
        DVec2::new(20.0, 0.0),
        DVec2::new(20.0, 20.0),
        DVec2::new(0.0, 20.0),
    ];
    sketch.curves = vec![
        SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
        SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
        SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
        SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
    ];
    sketch.regions = vec![SketchRegion {
        index: 0,
        outer_ccw: sketch.points.clone(),
        holes_ccw: vec![],
        area_mm2: 400.0,
        centroid_uv: DVec2::new(10.0, 10.0),
    }];
    sketch.visible = true;

    // Pick region in 3D
    let ray_o = DVec3::new(10.0, 10.0, 50.0);
    let ray_d = DVec3::NEG_Z;
    let hit = pick_sketch_region_3d(&[&sketch], ray_o, ray_d);
    assert_eq!(hit, Some((RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }, 50.0)));

    // Region rendering when committed (unselected subtle fill)
    let overlay_committed = SketchOverlayInput::default();
    let geom_c = build_dynamic_overlay(&[&sketch], &overlay_committed, None);
    assert_eq!(geom_c.alpha_verts.len(), 6); // 2 triangles = 6 vertices
    assert!((geom_c.alpha_verts[0].color[3] - 0.10).abs() < 1e-3); // subtle 0.10 alpha

    // Region rendering when selected (amber highlight)
    let rref = RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() };
    let overlay_sel = SketchOverlayInput {
        selected_regions: &[rref],
        ..Default::default()
    };
    let geom_s = build_dynamic_overlay(&[&sketch], &overlay_sel, None);
    assert!((geom_s.alpha_verts[0].color[0] - 0.98).abs() < 1e-3);
    assert!((geom_s.alpha_verts[0].color[3] - 0.42).abs() < 1e-3);
}

#[test]
fn test_smart_dimensions_and_curves_rendering() {
    let mut sketch = SketchData::new(2, "S2".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![
        DVec2::new(0.0, 0.0),
        DVec2::new(30.0, 0.0),
        DVec2::new(15.0, 20.0),
    ];
    sketch.curves = vec![
        SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
        SketchCurve::Circle { id: 2, center_idx: 2, radius_mm: 8.0 },
    ];
    sketch.constraints = vec![
        SketchConstraint::Dimension {
            id: 10,
            kind: DimensionKind::Horizontal { p0: 0, p1: 1 },
            value_mm: 30.0,
            label_pos_uv: DVec2::new(15.0, -10.0),
            driven: false,
            tolerance: None,
            expression: None,
        },
        SketchConstraint::Dimension {
            id: 11,
            kind: DimensionKind::Diameter { curve_id: 2 },
            value_mm: 16.0,
            label_pos_uv: DVec2::new(28.0, 28.0),
            driven: false,
            tolerance: None,
            expression: None,
        },
    ];

    let inference = [(DVec2::new(0.0, 0.0), DVec2::new(0.0, 50.0))];
    let overlay = SketchOverlayInput {
        active_sketch: Some(&sketch),
        selected_curves: &[1],
        selected_points: &[0],
        inference_lines: &inference,
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);
    // Verify lines were produced for grid, inference line, curves, circle polyline, diamond/cross markers, witness lines
    assert!(!geom.line_verts.is_empty());

    // Check that selected curve #1 line vertex is gold/orange [1.0, 0.58, 0.10, 1.0]
    let has_gold_curve = geom.line_verts.iter().any(|v| {
        (v.color[0] - 1.0).abs() < 1e-3 && (v.color[1] - 0.58).abs() < 1e-3
    });
    assert!(has_gold_curve, "selected curve should be rendered in bright orange/gold");

    // Check that inference line is present
    let has_inference = geom.line_verts.iter().any(|v| {
        (v.color[0] - 1.0).abs() < 1e-3 && (v.color[1] - 0.65).abs() < 1e-3
    });
    assert!(has_inference, "inference line should be rendered in guide color");
}

#[test]
fn test_dashed_construction_curves() {
    let mut sketch = SketchData::new(3, "S3".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(20.0, 0.0)];
    sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
    sketch.construction_curves = vec![1];

    let overlay = SketchOverlayInput {
        active_sketch: Some(&sketch),
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);

    // A 20mm straight line dashed with 2.5mm dash / 1.5mm gap (period = 4.0mm) yields 5 dashes = 10 vertices
    let construction_line_verts: Vec<_> = geom
        .line_verts
        .iter()
        .filter(|v| {
            (v.color[0] - 0.48).abs() < 1e-2
                && (v.color[1] - 0.52).abs() < 1e-2
                && (v.color[2] - 0.62).abs() < 1e-2
        })
        .collect();
    assert_eq!(construction_line_verts.len(), 10);
}

#[test]
fn test_hidden_datums_rendering() {
    let hidden = |kinds: &[DatumKind]| {
        let mut t = Vec::new();
        for &k in kinds {
            apply_datum_display(&mut t, k, None, Some(false), None);
        }
        t
    };
    // 1. All datums visible (+ origin point)
    let overlay_all = SketchOverlayInput { show_datums: true, ..Default::default() };
    let geom_all = build_dynamic_overlay(&[], &overlay_all, None);
    assert_eq!(geom_all.alpha_verts.len(), 12, "3 datums * 4 vertices = 12");
    assert_eq!(geom_all.alpha_indices.len(), 18, "3 datums * 6 indices = 18");
    assert_eq!(geom_all.points.len(), 1, "origin point");

    // 2. Hide Top plane
    let t = hidden(&[DatumKind::Top]);
    let overlay_hide_top = SketchOverlayInput { show_datums: true, datum_display: &t, ..Default::default() };
    let geom_hide_top = build_dynamic_overlay(&[], &overlay_hide_top, None);
    assert_eq!(geom_hide_top.alpha_verts.len(), 8, "2 visible datums * 4 vertices = 8");
    assert_eq!(geom_hide_top.alpha_indices.len(), 12, "2 visible datums * 6 indices = 12");

    // 3. Hide all 3 datums individually, the origin and the X axis
    let t = hidden(&[DatumKind::Top, DatumKind::Front, DatumKind::Right, DatumKind::Origin, DatumKind::AxisX]);
    let overlay_hide_all = SketchOverlayInput { show_datums: true, datum_display: &t, ..Default::default() };
    let geom_hide_all = build_dynamic_overlay(&[], &overlay_hide_all, None);
    assert_eq!(geom_hide_all.alpha_verts.len(), 0, "all datums hidden = 0 alpha verts");
    assert!(geom_hide_all.points.is_empty(), "origin hidden");
    assert_eq!(geom_all.line_verts.len() - geom_hide_all.line_verts.len(), 3 * 8 + 2, "3 card borders + X axis");

    // 4. Display size: card corners follow the per-axis size, centred on the origin.
    let mut t = Vec::new();
    apply_datum_display(&mut t, DatumKind::Top, None, None, Some([200.0, 40.0]));
    for k in [DatumKind::Front, DatumKind::Right] {
        apply_datum_display(&mut t, k, None, Some(false), None);
    }
    let geom = build_dynamic_overlay(&[], &SketchOverlayInput { show_datums: true, datum_display: &t, ..Default::default() }, None);
    let xs: Vec<f32> = geom.alpha_verts.iter().map(|v| v.pos_field[0]).collect();
    let ys: Vec<f32> = geom.alpha_verts.iter().map(|v| v.pos_field[1]).collect();
    assert_eq!(xs, vec![-100.0, 100.0, 100.0, -100.0]);
    assert_eq!(ys, vec![-20.0, -20.0, 20.0, 20.0]);
}

#[test]
fn test_measure_overlay_rendering() {
    let overlay = SketchOverlayInput {
        measure_line_mm: Some(([0.0, 0.0, 0.0], [30.0, 40.0, 50.0])),
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);

    // Vivid gold-magenta direct line: [1.0, 0.35, 0.85, 1.0]
    let has_measure_direct = geom.line_verts.iter().any(|v| {
        (v.color[0] - 1.0).abs() < 1e-2
            && (v.color[1] - 0.35).abs() < 1e-2
            && (v.color[2] - 0.85).abs() < 1e-2
    });
    assert!(has_measure_direct, "measure line must be rendered in gold-magenta");

    // Dashed delta leg: red for X [0.92, 0.25, 0.25, 0.85]
    let has_delta_x = geom.line_verts.iter().any(|v| {
        (v.color[0] - 0.92).abs() < 1e-2
            && (v.color[1] - 0.25).abs() < 1e-2
            && (v.color[2] - 0.25).abs() < 1e-2
    });
    assert!(has_delta_x, "measure tool must render dashed delta leg for X");
}

#[test]
fn test_assembly_gizmo_rendering() {
    let overlay = SketchOverlayInput {
        gizmo_state: Some(([10.0, 20.0, 30.0], 25.0, Some(0))), // Hovered X-axis
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);

    // Hovered X-axis brightened to yellow: [1.0, 0.92, 0.20, 1.0]
    let has_hovered_x = geom.line_verts.iter().any(|v| {
        (v.color[0] - 1.0).abs() < 1e-2
            && (v.color[1] - 0.92).abs() < 1e-2
            && (v.color[2] - 0.20).abs() < 1e-2
    });
    assert!(has_hovered_x, "hovered X-axis must be brightened to yellow");

    // +Y axis green: [0.22, 0.85, 0.35, 1.0]
    let has_y_axis = geom.line_verts.iter().any(|v| {
        (v.color[0] - 0.22).abs() < 1e-2
            && (v.color[1] - 0.85).abs() < 1e-2
            && (v.color[2] - 0.35).abs() < 1e-2
    });
    assert!(has_y_axis, "Y-axis must be rendered in green");
}

#[test]
fn test_user_points_and_dimension_color_priority() {
    let mut sketch = SketchData::new(88, "TestSketch".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![
        DVec2::new(0.0, 0.0),   // 0
        DVec2::new(50.0, 0.0),  // 1
        DVec2::new(25.0, 25.0), // 2 (user point)
    ];
    sketch.user_points = vec![2];

    // Constraint 0: Driving dimension (gold-amber [0.96, 0.78, 0.22, 0.95])
    sketch.constraints.push(SketchConstraint::Dimension {
        id: 1,
        kind: DimensionKind::Horizontal { p0: 0, p1: 1 },
        value_mm: 50.0,
        label_pos_uv: DVec2::new(25.0, -10.0),
        driven: false,
        tolerance: None,
        expression: None,
    });

    // Constraint 1: Driven dimension (silver-gray [0.58, 0.64, 0.72, 0.90])
    sketch.constraints.push(SketchConstraint::Dimension {
        id: 2,
        kind: DimensionKind::Vertical { p0: 0, p1: 1 },
        value_mm: 0.0,
        label_pos_uv: DVec2::new(-10.0, 0.0),
        driven: true,
        tolerance: None,
        expression: None,
    });

    let overlay = SketchOverlayInput {
        active_sketch: Some(&sketch),
        hovered_constraint_idx: Some(1), // Constraint 1 is hovered -> bright cyan
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);

    // User point 2 should be rendered in vivid blue [0.20, 0.65, 1.0, 1.0]
    let has_user_point = geom.points.iter().any(|v| {
        (v.fill[0] - 0.20).abs() < 1e-2
            && (v.fill[1] - 0.65).abs() < 1e-2
            && (v.fill[2] - 1.0).abs() < 1e-2
    });
    assert!(has_user_point, "user point must be rendered in vivid blue");

    // Driving dimension 0: gold-amber [0.96, 0.78, 0.22, 0.95]
    let has_driving_dim = geom.line_verts.iter().any(|v| {
        (v.color[0] - 0.96).abs() < 1e-2
            && (v.color[1] - 0.78).abs() < 1e-2
            && (v.color[2] - 0.22).abs() < 1e-2
    });
    assert!(has_driving_dim, "driving dimension must be rendered in gold-amber");

    // Hovered dimension 1: bright cyan [0.12, 0.85, 1.0, 1.0]
    let has_hovered_dim = geom.line_verts.iter().any(|v| {
        (v.color[0] - 0.12).abs() < 1e-2
            && (v.color[1] - 0.85).abs() < 1e-2
            && (v.color[2] - 1.0).abs() < 1e-2
    });
    assert!(has_hovered_dim, "hovered dimension must be rendered in bright cyan");
}

#[test]
fn test_sketch_point_zoom_scaling() {
    let mut sketch = SketchData::new(1, "S".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
    sketch.points = vec![DVec2::new(10.0, 10.0)];
    sketch.user_points = vec![0];
    sketch.visible = true;

    // Normal distance (180mm -> pt_scale = 1.0)
    let overlay_180 = SketchOverlayInput {
        active_sketch: Some(&sketch),
        camera_distance_mm: 180.0,
        ..Default::default()
    };
    let geom_180 = build_dynamic_overlay(&[], &overlay_180, None);

    // Zoomed in (36mm -> pt_scale = 0.2)
    let overlay_36 = SketchOverlayInput {
        active_sketch: Some(&sketch),
        camera_distance_mm: 36.0,
        ..Default::default()
    };
    let geom_36 = build_dynamic_overlay(&[], &overlay_36, None);

    // Points are screen-space sprites: same pixel radius at every zoom, centered on the point.
    let dots = |g: &inventia_render::BuiltGpuGeometry| -> Vec<[f32; 4]> {
        g.points.iter().filter(|v| (v.fill[0] - 0.20).abs() < 1e-2 && (v.fill[1] - 0.65).abs() < 1e-2).map(|v| v.pos_radius).collect()
    };
    let (d180, d36) = (dots(&geom_180), dots(&geom_36));
    assert_eq!(d180.len(), 1);
    assert_eq!(d36.len(), 1);
    assert_eq!(d180[0][3], d36[0][3], "constant pixel radius at any zoom");
    assert!((d180[0][0] - 10.0).abs() < 1e-4 && (d180[0][1] - 10.0).abs() < 1e-4);
    assert!(geom_180.line_verts.iter().all(|v| (v.color[0] - 0.20).abs() > 1e-2 || (v.color[1] - 0.65).abs() > 1e-2), "no line-circle dots");
}

#[test]
fn test_candidate_mate_points_rendering() {
    let overlay = SketchOverlayInput {
        candidate_mate_points: vec![[15.0, 25.0, 35.0]],
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);
    let has_candidate_marker = geom.line_verts.iter().any(|v| {
        (v.pos_id[0] - 15.0).abs() < 5.0
            && (v.pos_id[1] - 25.0).abs() < 5.0
            && (v.pos_id[2] - 35.0).abs() < 5.0
            && (v.color[0] - 0.20).abs() < 1e-2 // cyan color
    });
    assert!(has_candidate_marker, "candidate mate point marker must be rendered");
}

#[test]
fn test_assembly_gizmo_pivot_axis_6_rendering() {
    let overlay = SketchOverlayInput {
        gizmo_state: Some(([0.0, 0.0, 0.0], 50.0, Some(6))),
        ..Default::default()
    };

    let geom = build_dynamic_overlay(&[], &overlay, None);
    // Center octahedron highlighted in bright yellow [1.0, 0.92, 0.20, 1.0]
    let has_pivot_highlight = geom.line_verts.iter().any(|v| {
        (v.color[0] - 1.0).abs() < 1e-2
            && (v.color[1] - 0.92).abs() < 1e-2
            && (v.color[2] - 0.20).abs() < 1e-2
            && (v.pos_id[0].abs() < 10.0 && v.pos_id[1].abs() < 10.0 && v.pos_id[2].abs() < 10.0)
    });
    assert!(has_pivot_highlight, "axis 6 hover must highlight center pivot octahedron");
}

// ---------------------------------------------------------------------------------------------
// Retained instanced scene API (the path the client uses).
// ---------------------------------------------------------------------------------------------

fn tri_part(part_id: u32, x0: f32, face: u32, visible: bool, transparent: bool) -> PartBody {
    PartBody {
            info: Default::default(),
        part_id,
        name: format!("Part {part_id}"),
        color_rgba: [0.5, 0.5, 0.5, 1.0],
        visible,
        transparent,
        mesh: BRepSceneMesh {
            positions_mm: vec![[x0, 0.0, 0.0], [x0 + 10.0, 0.0, 0.0], [x0, 10.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            vertex_face_ids: vec![face; 3],
            indices: vec![0, 1, 2],
            edges: vec![EdgePolyline { edge_id: face + 100, part_id, local_edge_index: 0, points_mm: vec![[x0, 0.0, 0.0], [x0 + 10.0, 0.0, 0.0]] }],
            ..Default::default()
        }.into(),
        material: None,
        mass_props: inventia_protocol::PartMassProps::default(),
        mate_references: Vec::new(),
    }
}

fn part_drawables(parts: &[PartBody], selected: Option<u32>) -> Vec<inventia_render::DrawableDesc<'_>> {
    parts
        .iter()
        .map(|p| inventia_render::DrawableDesc {
            kind: inventia_render::DrawableKind::Part { tab_id: 1, part_id: p.part_id },
            source_tab: 1,
            source_part: p.part_id,
            mesh: &p.mesh,
            model: glam::Mat4::IDENTITY,
            color: p.color_rgba,
            visible: p.visible,
            transparent: p.transparent,
            selected: selected == Some(p.part_id),
            highlight_edges: false,
        })
        .collect()
}

#[test]
fn test_retained_scene_multibody_selection_visibility_and_picking() {
    let parts = vec![tri_part(1, 0.0, 1, true, false), tri_part(2, 20.0, 2, false, false), tri_part(3, 40.0, 3, true, true)];
    let mut scene = inventia_render::RetainedScene::new_synchronous();
    let input = inventia_render::SceneSyncInput { generation: 1, drawables: part_drawables(&parts, Some(1)), ..Default::default() };
    scene.sync(&input);
    scene.mark_all_ready_resident();
    scene.sync(&input);

    let records = scene.records();
    assert_eq!(records.len(), 3, "hidden parts keep a slot (visibility is a flag, not a rebuild)");
    let rec1 = records.iter().find(|r| r.color[0] > 0.6).expect("selected part brightened");
    assert!((rec1.color[0] - 0.705).abs() < 1e-3, "0.5 * 1.25 + 0.08");
    assert!(records.iter().any(|r| (r.color[3] - 0.35).abs() < 1e-6), "transparent part uses alpha 0.35");

    let ps = scene.pick_scene();
    let hit = ps.pick_face(DVec3::new(2.0, 2.0, 50.0), DVec3::NEG_Z).expect("part 1 hit");
    assert_eq!((hit.part_id, hit.face_id), (1, 1));
    assert!(ps.pick_face(DVec3::new(22.0, 2.0, 50.0), DVec3::NEG_Z).is_none(), "hidden part is not pickable");

    // Toggling visibility rewrites one record and keeps every mesh.
    let mut parts2 = parts.clone();
    parts2[1].visible = true;
    scene.sync(&inventia_render::SceneSyncInput { generation: 1, drawables: part_drawables(&parts2, Some(1)), ..Default::default() });
    assert_eq!(scene.stats().slots_written_last_sync, 1);
    assert_eq!(scene.stats().meshes_submitted, 3);
    let ps = scene.pick_scene();
    assert_eq!(ps.pick_face(DVec3::new(22.0, 2.0, 50.0), DVec3::NEG_Z).map(|h| h.part_id), Some(2));
}

#[test]
fn test_dynamic_overlay_skips_part_meshes_and_includes_caps() {
    let parts = vec![tri_part(1, 0.0, 1, true, false)];
    let overlay = SketchOverlayInput { parts: &parts, show_datums: true, ..Default::default() };
    let dynamic = inventia_render::build_dynamic_overlay(&[], &overlay, None);
    assert!(dynamic.opaque_verts.is_empty(), "part triangles are drawn instanced, not in the overlay");
    assert!(!dynamic.alpha_verts.is_empty(), "datum cards stay in the overlay");

    let caps = inventia_render::BuiltGpuGeometry {
        opaque_verts: vec![inventia_math::GpuMeshVertex { pos_field: [0.0; 4], normal_face: [0.0, 0.0, 1.0, 0.0], color: [1.0; 4] }; 3],
        opaque_indices: vec![0, 1, 2],
        ..Default::default()
    };
    let with_caps = inventia_render::build_dynamic_overlay(&[], &overlay, Some(&caps));
    assert_eq!(with_caps.opaque_indices.len(), 3);
}

/// Mate reference pucks, their centre dots and candidate markers are in the x-ray layer
/// (drawn after parts without depth test) and keep their screen size when zoomed far out.
#[test]
fn mate_references_and_candidates_are_xray_with_screen_space_size() {
    use inventia_math::MateFrame;
    use inventia_render::scene_builder::{MATE_REFERENCE_DOT_RADIUS_PX, mate_marker_scale};

    let mc = [MateFrame { origin_local_mm: [10.0, 0.0, 0.0], ..Default::default() }];
    let build = |dist: f32| {
        let overlay = SketchOverlayInput {
            mate_references_3d: &mc,
            hovered_mate_reference: Some(MateFrame::default()),
            candidate_mate_points: vec![[0.0, 30.0, 0.0]],
            candidate_mate_squares: vec![[0.0, -30.0, 0.0]],
            camera_distance_mm: dist,
            ..Default::default()
        };
        build_dynamic_overlay(&[], &overlay, None)
    };
    let in_ranges = |i: usize, ranges: &[std::ops::Range<u32>]| ranges.iter().any(|r| r.contains(&(i as u32)));

    let geom = build(180.0);
    // Two pucks (16 ring + 3 axis segments each), a candidate sphere marker (3 x 12 ring + 2
    // cross segments) and a candidate box (12 segments): one x-ray block ending the overlay.
    let expected = 2 * 2 * (16 + 3) + 2 * (3 * 12 + 2) + 2 * 12;
    let last = geom.xray_line_ranges.last().expect("x-ray range").clone();
    assert_eq!(last.len(), expected, "every connector / candidate line is x-ray");
    assert_eq!(last.end as usize, geom.line_verts.len(), "the connector block ends the overlay");

    // One constant-pixel dot per connector (explicit + hovered), all x-ray.
    let dots: Vec<usize> = (0..geom.points.len()).filter(|&i| geom.points[i].pos_radius[3] == MATE_REFERENCE_DOT_RADIUS_PX).collect();
    assert_eq!(dots.len(), 2, "one dot per connector");
    assert!(dots.iter().all(|&i| in_ranges(i, &geom.xray_point_ranges)));
    assert!((geom.points[dots[0]].pos_radius[0] - 10.0).abs() < 1e-6);

    // Zoomed out 100x: the puck grows 100x in world size (same size on screen), no cap.
    let radius = |g: &inventia_render::BuiltGpuGeometry| {
        last_block(g).iter().map(|v| ((v.pos_id[0] - 10.0).powi(2) + v.pos_id[1].powi(2)).sqrt()).filter(|r| r.is_finite()).fold(0.0f32, f32::max)
    };
    fn last_block(g: &inventia_render::BuiltGpuGeometry) -> Vec<inventia_math::GpuLineVertex> {
        let r = g.xray_line_ranges.last().unwrap();
        // The first 32 vertices of the block: the explicit connector's 16 ring segments.
        g.line_verts[r.start as usize..r.start as usize + 32].to_vec()
    }
    let (near_r, far_r) = (radius(&geom), radius(&build(18_000.0)));
    assert!((far_r / near_r - 100.0).abs() < 1.0, "puck radius scales with distance: {near_r} -> {far_r}");
    assert!((mate_marker_scale(18_000.0) / mate_marker_scale(180.0) - 100.0).abs() < 1e-3);
}

/// Axis-aligned box `[-h, h]^3`, face ids 1..=6 (+X, -X, +Y, -Y, +Z, -Z), edge ids 101..=112.
fn box_mesh(h: f32) -> BRepSceneMesh {
    use glam::Vec3;
    let mut m = BRepSceneMesh::default();
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
    ];
    for (fi, (n, u, v)) in faces.iter().enumerate() {
        let (n, u, v) = (Vec3::from_array(*n), Vec3::from_array(*u), Vec3::from_array(*v));
        let base = m.positions_mm.len() as u32;
        for (a, b) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
            m.positions_mm.push(((n + u * a + v * b) * h).to_array());
            m.normals.push(n.to_array());
            m.vertex_face_ids.push(fi as u32 + 1);
        }
        m.indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    let c = |x: f32, y: f32, z: f32| [x * h, y * h, z * h];
    let segs = [
        (c(-1., -1., -1.), c(1., -1., -1.)),
        (c(1., -1., -1.), c(1., 1., -1.)),
        (c(1., 1., -1.), c(-1., 1., -1.)),
        (c(-1., 1., -1.), c(-1., -1., -1.)),
        (c(-1., -1., 1.), c(1., -1., 1.)),
        (c(1., -1., 1.), c(1., 1., 1.)),
        (c(1., 1., 1.), c(-1., 1., 1.)),
        (c(-1., 1., 1.), c(-1., -1., 1.)),
        (c(-1., -1., -1.), c(-1., -1., 1.)),
        (c(1., -1., -1.), c(1., -1., 1.)),
        (c(1., 1., -1.), c(1., 1., 1.)),
        (c(-1., 1., -1.), c(-1., 1., 1.)),
    ];
    for (k, (a, b)) in segs.into_iter().enumerate() {
        let eid = 101 + k as u32;
        m.edges.push(EdgePolyline { edge_id: eid, part_id: 1, local_edge_index: eid - 100, points_mm: vec![a, b] });
    }
    m.bounds = Some(inventia_math::Aabb3::from_points(m.positions_mm.iter().map(|p| Vec3::from_array(*p))));
    m
}

/// `pick_all` lists every face, edge and vertex along the pick ray, occluded ones
/// included, once each, sorted by depth.
#[test]
fn pick_all_lists_everything_under_the_cursor_sorted_by_depth() {
    use inventia_render::{DrawableDesc, DrawableKind, OrbitCamera, RetainedScene, SceneHit, SceneSyncInput};
    let mesh = box_mesh(10.0);
    let drawable = |id: u64, z: f32| DrawableDesc {
        kind: DrawableKind::Instance { instance_id: id },
        source_tab: 1,
        source_part: 1,
        mesh: &mesh,
        model: glam::Mat4::from_translation(glam::Vec3::new(0.0, 0.0, z)),
        color: [0.5, 0.5, 0.5, 1.0],
        visible: true,
        transparent: false,
        selected: false,
        highlight_edges: false,
    };
    // Lower box z in [0, 20], upper box z in [30, 50].
    let input = SceneSyncInput { generation: 1, drawables: vec![drawable(1, 10.0), drawable(2, 40.0)], ..Default::default() };
    let mut scene = RetainedScene::new_synchronous();
    scene.sync(&input);
    scene.mark_all_ready_resident();
    scene.sync(&input);
    let ps = scene.pick_scene();

    for ortho in [true, false] {
        let mut cam = OrbitCamera { orthographic: ortho, distance_mm: 200.0, ..Default::default() };
        cam.set_view_direction(glam::Vec3::Z);
        let vp = inventia_math::Vec2::new(800.0, 600.0);
        let sorted = |hits: &[SceneHit]| hits.windows(2).all(|w| w[0].distance_mm() <= w[1].distance_mm());

        // Centre pixel: both boxes' top and bottom faces, nothing else.
        let hits = ps.pick_all(&cam, vp * 0.5, vp, 4.0);
        let faces: Vec<(u64, u32)> = hits
            .iter()
            .filter_map(|h| match h {
                SceneHit::Face(f) => Some((f.instance_id().unwrap(), f.face_id)),
                _ => None,
            })
            .collect();
        assert_eq!(faces, vec![(2, 5), (2, 6), (1, 5), (1, 6)], "ortho={ortho}: every face along the ray, front to back");
        assert_eq!(hits.len(), 4, "no edges / vertices at the centre");
        assert!(sorted(&hits));

        // On a corner of both boxes (they line up from the top): vertices and edges of both.
        let corner = cam.world_to_screen([10.0, 10.0, 50.0], vp).expect("on screen");
        let hits = ps.pick_all(&cam, corner, vp, 3.0);
        assert!(sorted(&hits), "ortho={ortho}: sorted by depth");
        let mut edge_keys: Vec<(u64, u32)> = Vec::new();
        let mut vert_keys: Vec<(u64, [i64; 3])> = Vec::new();
        for h in &hits {
            match h {
                SceneHit::Edge(e) => edge_keys.push((e.instance_id().unwrap(), e.edge_ref.edge_id)),
                SceneHit::Vertex { hit, .. } => vert_keys.push((hit.kind.unwrap().instance_id().unwrap(), hit.point_mm.to_array().map(|v| v.round() as i64))),
                SceneHit::Face(_) => {}
            }
        }
        let (n_e, n_v) = (edge_keys.len(), vert_keys.len());
        edge_keys.sort_unstable();
        edge_keys.dedup();
        vert_keys.sort_unstable();
        vert_keys.dedup();
        assert_eq!((edge_keys.len(), vert_keys.len()), (n_e, n_v), "no duplicates");
        // Each box: corner vertices on top and bottom; the vertical edge and the 2 + 2
        // horizontal edges meeting at them.
        // (Perspective: only the upper box's top corner lies on the ray; the corners below
        // project closer to the view centre.)
        let expected: &[(u64, u32)] = if ortho {
            assert_eq!(n_v, 4, "ortho: all four stacked corners: {vert_keys:?}");
            &[(1, 102), (1, 103), (1, 106), (1, 107), (1, 111), (2, 102), (2, 103), (2, 106), (2, 107), (2, 111)]
        } else {
            assert!(vert_keys.contains(&(2, [10, 10, 50])), "perspective: top corner: {vert_keys:?}");
            &[(2, 106), (2, 107), (2, 111)]
        };
        for key in expected {
            assert!(edge_keys.contains(key), "ortho={ortho}: edge {key:?}: {edge_keys:?}");
        }
        // The upper box's top corner is the first entity.
        match hits.first() {
            Some(SceneHit::Vertex { hit, .. }) => assert!((hit.point_mm.z - 50.0).abs() < 1e-3),
            other => panic!("ortho={ortho}: first hit {other:?}"),
        }
    }
}
