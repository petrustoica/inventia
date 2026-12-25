use inventia_kernel::{CadKernel, OcctKernel, PartOverrides, refresh_sketch_loops};
use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::{
    BooleanData, BooleanOp, ChamferData, ChamferMode, EdgeRef, ExtrudeData, ExtrudeMode,
    FaceDescriptor, FaceSurfaceKind, FeatureId, FeatureNode, FilletData, MirrorData, RegionRef,
    RevolveAxis, RevolveData, SketchData, SketchPlaneRef, SketchSegment,
};

fn make_rect_sketch(id: FeatureId, min: DVec2, max: DVec2) -> SketchData {
    let mut s = SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![
        DVec2::new(min.x, min.y),
        DVec2::new(max.x, min.y),
        DVec2::new(max.x, max.y),
        DVec2::new(min.x, max.y),
    ];
    s.segments = vec![
        SketchSegment { start_idx: 0, end_idx: 1 },
        SketchSegment { start_idx: 1, end_idx: 2 },
        SketchSegment { start_idx: 2, end_idx: 3 },
        SketchSegment { start_idx: 3, end_idx: 0 },
    ];
    s
}

#[test]
fn region_filtered_extrude_single_region() {
    let mut kernel = OcctKernel::default();
    let mut s = make_rect_sketch(1, DVec2::new(-40.0, -30.0), DVec2::new(40.0, 30.0));
    let base = s.points.len();
    s.points.extend([
        DVec2::new(-10.0, -10.0),
        DVec2::new(10.0, -10.0),
        DVec2::new(10.0, 10.0),
        DVec2::new(-10.0, 10.0),
    ]);
    s.segments.extend([
        SketchSegment { start_idx: base, end_idx: base + 1 },
        SketchSegment { start_idx: base + 1, end_idx: base + 2 },
        SketchSegment { start_idx: base + 2, end_idx: base + 3 },
        SketchSegment { start_idx: base + 3, end_idx: base },
    ]);
    refresh_sketch_loops(&mut s);
    assert_eq!(s.regions.len(), 2);

    let e1 = ExtrudeData {
        id: 2,
        name: "Inner Boss".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 1, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 15.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e1)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).unwrap();
    assert_eq!(out.merged_scene().faces.len(), 6);
    assert_eq!(out.merged_scene().edges.len(), 12);
    assert_eq!(out.parts.len(), 1);
}

#[test]
fn revolve_produces_valid_solid_cylinder() {
    let mut kernel = OcctKernel::default();
    let mut s = SketchData::new(1, "Sketch 1".into(), SketchPlaneRef::Datum(DatumPlane::Front));
    s.points = vec![
        DVec2::new(5.0, 0.0),
        DVec2::new(15.0, 0.0),
        DVec2::new(15.0, 20.0),
        DVec2::new(5.0, 20.0),
    ];
    s.segments = vec![
        SketchSegment { start_idx: 0, end_idx: 1 },
        SketchSegment { start_idx: 1, end_idx: 2 },
        SketchSegment { start_idx: 2, end_idx: 3 },
        SketchSegment { start_idx: 3, end_idx: 0 },
    ];
    let r1 = RevolveData {
        id: 2,
        name: "Revolve Torus-Ring".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        axis: RevolveAxis::WorldZ,
        angle_deg: 360.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Revolve(r1)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Revolve should succeed");
    assert_eq!(out.parts.len(), 1);
    assert!(!out.merged_scene().faces.is_empty());
    assert!(!out.merged_scene().indices.is_empty());
    let bounds = out.merged_scene().bounds.expect("Should have non-empty bounds");
    assert!(bounds.extents().x > 25.0);
}

#[test]
fn multi_body_part_body_creation_with_unique_face_ids() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Base Body".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 10.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let s2 = make_rect_sketch(3, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
    let e2 = ExtrudeData {
        id: 4,
        name: "Second Body".into(),
        sketch_id: 3,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 20.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![
        FeatureNode::Sketch(s1), FeatureNode::Extrude(e1),
        FeatureNode::Sketch(s2), FeatureNode::Extrude(e2),
    ];

    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).unwrap();
    assert_eq!(out.parts.len(), 2);
    assert_eq!(out.parts[0].name, "Part 1");
    assert_eq!(out.parts[1].name, "Part 2");
    assert_ne!(out.parts[0].color_rgba, out.parts[1].color_rgba);

    assert_eq!(out.merged_scene().faces.len(), 12);
    let part1_fids: Vec<u32> = out.parts[0].mesh.faces.iter().map(|f| f.face_id).collect();
    let part2_fids: Vec<u32> = out.parts[1].mesh.faces.iter().map(|f| f.face_id).collect();
    for id in &part1_fids {
        assert!(!part2_fids.contains(id), "Face IDs must be globally unique");
    }
}

#[test]
fn extrude_circle_creates_exact_analytic_cylinder() {
    let mut kernel = OcctKernel::default();
    let mut s = SketchData::new(1, "Circle Sketch".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(0.0, 0.0)];
    s.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 12.5 }];
    refresh_sketch_loops(&mut s);

    let e = ExtrudeData {
        id: 2,
        name: "Cylinder Boss".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 30.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild circle extrude");
    assert_eq!(out.parts.len(), 1);
    assert_eq!(out.merged_scene().faces.len(), 3);
    let merged = out.merged_scene();
    let cylinder_face = merged.faces.iter().find(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { .. }));
    assert!(cylinder_face.is_some(), "Must have exact Cylinder face");
    if let Some(FaceDescriptor { kind: FaceSurfaceKind::Cylinder { radius_mm, .. }, .. }) = cylinder_face {
        assert!((radius_mm - 12.5).abs() < 1e-4, "Radius must be accurate to 1e-4: got {radius_mm}");
    }
}

#[test]
fn extrude_two_disjoint_circles_creates_separate_part_bodies() {
    let mut kernel = OcctKernel::default();
    let mut s = SketchData::new(1, "Two Circles".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(-30.0, 0.0), DVec2::new(30.0, 0.0)];
    s.curves = vec![
        inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 8.0 },
        inventia_math::SketchCurve::Circle { id: 2, center_idx: 1, radius_mm: 10.0 },
    ];
    refresh_sketch_loops(&mut s);
    assert_eq!(s.regions.len(), 2);

    let e = ExtrudeData {
        id: 2,
        name: "Disjoint Cylinders".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 20.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild disjoint circles");
    assert_eq!(out.parts.len(), 2, "Disjoint circles with ExtrudeMode::New must explode into 2 separate PartBodies!");
    assert_eq!(out.parts[0].name, "Part 1");
    assert_eq!(out.parts[1].name, "Part 2");
    assert_ne!(out.parts[0].part_id, out.parts[1].part_id);
}

#[test]
fn fillet_chamfer_mirror_boolean_produce_valid_solids() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Box 1".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 20.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    let out1 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild box");
    assert_eq!(out1.parts.len(), 1);

    let edge0 = out1.parts[0].mesh.edges[0].clone();
    let edge_ref = EdgeRef {
        part_id: 1,
        edge_id: edge0.edge_id,
        local_edge_index: edge0.local_edge_index,
        midpoint_mm: [
            0.5 * (edge0.points_mm[0][0] + edge0.points_mm.last().unwrap()[0]) as f64,
            0.5 * (edge0.points_mm[0][1] + edge0.points_mm.last().unwrap()[1]) as f64,
            0.5 * (edge0.points_mm[0][2] + edge0.points_mm.last().unwrap()[2]) as f64,
        ],
        pin: Default::default(),
    };

    let fillet = FilletData {
        id: 3,
        name: "Fillet 1".into(),
        edges: vec![edge_ref],
        radius_mm: 3.0,
    };
    features.push(FeatureNode::Fillet(fillet));
    let out_fillet = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild fillet");
    assert_eq!(out_fillet.parts.len(), 1);
    assert!(out_fillet.merged_scene().faces.len() > 6);

    let edge1 = out_fillet.parts[0].mesh.edges[2].clone();
    let edge_ref1 = EdgeRef {
        part_id: 1,
        edge_id: edge1.edge_id,
        local_edge_index: edge1.local_edge_index,
        midpoint_mm: [
            0.5 * (edge1.points_mm[0][0] + edge1.points_mm.last().unwrap()[0]) as f64,
            0.5 * (edge1.points_mm[0][1] + edge1.points_mm.last().unwrap()[1]) as f64,
            0.5 * (edge1.points_mm[0][2] + edge1.points_mm.last().unwrap()[2]) as f64,
        ],
        pin: Default::default(),
    };
    let chamfer = ChamferData {
        id: 4,
        name: "Chamfer 1".into(),
        edges: vec![edge_ref1],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 2.0,
        dist2_mm: 2.0,
        flip_direction: false,
    };
    features.push(FeatureNode::Chamfer(chamfer));
    let out_chamfer = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild chamfer equal");
    assert_eq!(out_chamfer.parts.len(), 1);

    let edge2 = out_chamfer.parts[0]
        .mesh
        .edges
        .iter()
        .find(|e| {
            let p0 = e.points_mm[0];
            let p1 = e.points_mm.last().unwrap();
            let len = ((p1[0] - p0[0]).powi(2) + (p1[1] - p0[1]).powi(2) + (p1[2] - p0[2]).powi(2)).sqrt();
            len > 15.0 && (p0[2] - 20.0).abs() < 1e-3 && (p1[2] - 20.0).abs() < 1e-3
        })
        .expect("Sharp top edge for chamfer 2")
        .clone();
    let edge_ref2 = EdgeRef {
        part_id: 1,
        edge_id: edge2.edge_id,
        local_edge_index: edge2.local_edge_index,
        midpoint_mm: [
            0.5 * (edge2.points_mm[0][0] + edge2.points_mm.last().unwrap()[0]) as f64,
            0.5 * (edge2.points_mm[0][1] + edge2.points_mm.last().unwrap()[1]) as f64,
            0.5 * (edge2.points_mm[0][2] + edge2.points_mm.last().unwrap()[2]) as f64,
        ],
        pin: Default::default(),
    };
    let chamfer2 = ChamferData {
        id: 5,
        name: "Chamfer 2".into(),
        edges: vec![edge_ref2],
        mode: ChamferMode::TwoDistances,
        dist1_mm: 1.5,
        dist2_mm: 3.0,
        flip_direction: false,
    };
    features.push(FeatureNode::Chamfer(chamfer2));
    let out_chamfer2 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild chamfer two dist");
    assert_eq!(out_chamfer2.parts.len(), 1);

    let mirror = MirrorData {
        id: 6,
        name: "Mirror 1".into(),
        target_parts: vec![1],
        mirror_plane: SketchPlaneRef::Datum(DatumPlane::Right),
        merge: false,
    };
    features.push(FeatureNode::Mirror(mirror));
    let out_mirror = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild mirror");
    assert_eq!(out_mirror.parts.len(), 2);

    let union_bool = BooleanData {
        id: 7,
        name: "Union All".into(),
        op: BooleanOp::Union,
        targets: vec![1],
        tools: vec![2],
        keep_tools: false,
    };
    features.push(FeatureNode::Boolean(union_bool));
    let out_union = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild union");
    assert_eq!(out_union.parts.len(), 1);
}

#[test]
fn update_preview_fast_without_rebuilding_upstream() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-50.0, -50.0), DVec2::new(50.0, 50.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Heavy Base".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 50.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Initial rebuild");

    let preview_ext = FeatureNode::Extrude(ExtrudeData {
        id: 3,
        name: "Preview Extrude".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 75.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::Add,
        target_parts: vec![1],
        merge_all: true,
    });

    let t0 = std::time::Instant::now();
    let (mesh, is_cut) = kernel.update_preview(Some(&preview_ext));
    let elapsed = t0.elapsed();
    assert!(mesh.is_some(), "Preview mesh must be generated");
    assert!(!is_cut);
    assert!(elapsed.as_millis() < 20, "update_preview took {:?}, must be < 20ms", elapsed);
}

#[test]
fn occt_extrude_boolean_and_step_export_roundtrip() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-30.0, -20.0), DVec2::new(30.0, 20.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Extrude 1".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 25.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let s2 = make_rect_sketch(3, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
    let e2 = ExtrudeData {
        id: 4,
        name: "Pocket Cut".into(),
        sketch_id: 3,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 25.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::Remove,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![
        FeatureNode::Sketch(s1), FeatureNode::Extrude(e1),
        FeatureNode::Sketch(s2), FeatureNode::Extrude(e2),
    ];

    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("OCCT rebuild should succeed");
    assert_eq!(out.merged_scene().faces.len(), 10);
    assert_eq!(out.merged_scene().edges.len(), 24);

    let step_path = std::env::temp_dir().join("inventia_occt_test_p2.step");
    kernel.export_step(&step_path).expect("STEP export should succeed");
    let meta = std::fs::metadata(&step_path).expect("STEP file exists");
    assert!(meta.len() > 500);
    let _ = std::fs::remove_file(&step_path);
}

#[test]
fn extrude_circle_has_zero_seam_edges() {
    let mut kernel = OcctKernel::default();
    let mut s = SketchData::new(1, "Circle Sketch".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(0.0, 0.0)];
    let radius = 10.0;
    let depth = 20.0;
    s.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: radius }];
    refresh_sketch_loops(&mut s);

    let e = ExtrudeData {
        id: 2,
        name: "Cylinder Boss".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: depth, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild circle extrude");
    assert_eq!(out.parts.len(), 1);
    let part = &out.parts[0];
    assert_eq!(part.mesh.edges.len(), 2, "Cylinder must have exactly 2 edges (top & bottom rims) and 0 vertical seam edges! Got: {}", part.mesh.edges.len());

    let expected_volume = std::f64::consts::PI * radius * radius * depth;
    let actual_volume = part.mass_props.volume_mm3;
    let err_pct = (actual_volume - expected_volume).abs() / expected_volume;
    assert!(err_pct < 0.01, "Volume error must be < 1%: expected {expected_volume}, got {actual_volume}");
}

#[test]
fn direct_planar_face_extrude_and_step_import_roundtrip() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Base Box".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 10.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    let out1 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild base box");
    assert_eq!(out1.parts.len(), 1);

    let step_path = std::env::temp_dir().join("inventia_test_direct_face.step");
    kernel.export_step(&step_path).expect("Export STEP");

    // Clear kernel features and import STEP file
    let mut import_features = vec![
        FeatureNode::ImportStep(inventia_protocol::ImportStepData {
            id: 10,
            name: "Imported Box".into(),
            path: step_path.to_string_lossy().into_owned(),
        }),
    ];
    let out_imp = kernel.rebuild(&mut import_features, None, None, &PartOverrides::default()).expect("Rebuild import");
    assert_eq!(out_imp.parts.len(), 1);
    let imported_part = &out_imp.parts[0];
    assert_eq!(imported_part.mesh.faces.len(), 6);

    // Find the top planar face (z = 10, normal = [0, 0, 1])
    let top_face = imported_part.mesh.faces.iter().find(|f| match f.kind {
        FaceSurfaceKind::Plane { normal, .. } => normal.z > 0.9,
        _ => false,
    }).expect("Top face must exist");

    let face_ref = inventia_protocol::FaceRef {
        part_id: imported_part.part_id,
        face_id: top_face.face_id,
        centroid_mm: [0.0, 0.0, 10.0],
        normal: [0.0, 0.0, 1.0],
        pin: Default::default(),
    };

    let face_extrude = ExtrudeData {
        id: 11,
        name: "Face Extrude Boss".into(),
        sketch_id: 0,
        selected_regions: Vec::new(),
        selected_faces: vec![face_ref],
        depth_mm: 15.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::Add,
        target_parts: vec![imported_part.part_id],
        merge_all: true,
    };
    import_features.push(FeatureNode::Extrude(face_extrude));

    let out_ext = kernel.rebuild(&mut import_features, None, None, &PartOverrides::default()).expect("Rebuild face extrude");
    assert_eq!(out_ext.parts.len(), 1);
    let bounds = out_ext.parts[0].mesh.bounds.expect("Non-empty bounds");
    assert!((bounds.max.z - 25.0).abs() < 1e-3, "Height should be 10 + 15 = 25 mm, got {}", bounds.max.z);

    let _ = std::fs::remove_file(&step_path);
}

#[test]
fn rollback_before_fillet_restores_sharp_upstream_body() {
    let mut kernel = OcctKernel::default();
    let s1 = make_rect_sketch(1, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0));
    let e1 = ExtrudeData {
        id: 2,
        name: "Box".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 20.0, depth_expr: None, offset_mm: 0.0, offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };
    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    let out1 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild box");
    assert_eq!(out1.parts[0].mesh.faces.len(), 6);

    let edge0 = out1.parts[0].mesh.edges[0].clone();
    let edge_ref = EdgeRef {
        part_id: 1,
        edge_id: edge0.edge_id,
        local_edge_index: edge0.local_edge_index,
        midpoint_mm: [
            0.5 * (edge0.points_mm[0][0] + edge0.points_mm.last().unwrap()[0]) as f64,
            0.5 * (edge0.points_mm[0][1] + edge0.points_mm.last().unwrap()[1]) as f64,
            0.5 * (edge0.points_mm[0][2] + edge0.points_mm.last().unwrap()[2]) as f64,
        ],
        pin: Default::default(),
    };

    let fillet_id = 3;
    let fillet = FilletData {
        id: fillet_id,
        name: "Fillet 1".into(),
        edges: vec![edge_ref],
        radius_mm: 3.0,
    };
    features.push(FeatureNode::Fillet(fillet));

    // Normal rebuild without rollback: faces > 6
    let out_fillet = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild with fillet");
    assert!(out_fillet.parts[0].mesh.faces.len() > 6);

    // Rebuild with rollback_before = Some(fillet_id): sharp box with exactly 6 faces!
    let out_rolled_back = kernel.rebuild(&mut features, None, Some(fillet_id), &PartOverrides::default()).expect("Rebuild rolled back");
    assert_eq!(out_rolled_back.parts[0].mesh.faces.len(), 6, "Rolled-back body must restore sharp box with 6 faces!");

    // And update_preview against the pre-rollback bodies works!
    let preview_fillet = FeatureNode::Fillet(FilletData {
        id: fillet_id,
        name: "Fillet 1".into(),
        edges: vec![edge_ref],
        radius_mm: 3.0,
    });
    let (preview_mesh, is_cut) = kernel.update_preview(Some(&preview_fillet));
    assert!(preview_mesh.is_some(), "Preview mesh against pre-rollback body must succeed");
    assert!(!is_cut);
}


#[test]
fn extrude_offset_mm_translates_solid_along_normal() {
    let mut kernel = OcctKernel::default();
    let mut s = make_rect_sketch(1, DVec2::new(-20.0, -10.0), DVec2::new(20.0, 10.0));
    refresh_sketch_loops(&mut s);

    let e1 = ExtrudeData {
        id: 2,
        name: "Offset Extrude".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 20.0,
        depth_expr: None,
        offset_mm: 15.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e1)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild offset extrude");
    assert_eq!(out.parts.len(), 1);
    let bounds = out.parts[0].mesh.bounds.expect("bounds");
    assert!((bounds.min.z - 15.0).abs() < 1e-2, "Expected min.z ~ 15.0, got {}", bounds.min.z);
    assert!((bounds.max.z - 35.0).abs() < 1e-2, "Expected max.z ~ 35.0, got {}", bounds.max.z);
}

#[test]
fn export_faces_dxf_and_selected_step() {
    let mut kernel = OcctKernel::default();
    let mut s = make_rect_sketch(1, DVec2::new(-30.0, -20.0), DVec2::new(30.0, 20.0));
    refresh_sketch_loops(&mut s);

    let e1 = ExtrudeData {
        id: 2,
        name: "Box".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 10.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e1)];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild box");
    let part_id = out.parts[0].part_id;

    let temp_dir = std::env::temp_dir();
    let dxf_path = temp_dir.join("inventia_test_face_export.dxf");
    let dxf_str = dxf_path.to_str().unwrap();

    let bytes = kernel.export_faces_dxf_file(dxf_str, &[]).expect("Export DXF");
    assert!(bytes > 0);
    let content = std::fs::read_to_string(&dxf_path).expect("Read DXF");
    assert!(content.contains("SECTION") && content.contains("LINE"));
    assert!(content.contains("LINE"));
    assert!(content.contains("EOF"));
    let _ = std::fs::remove_file(&dxf_path);

    let step_path = temp_dir.join("inventia_test_selected_export.step");
    let step_str = step_path.to_str().unwrap();
    let step_bytes = kernel.export_selected_step_file(step_str, &[part_id]).expect("Export selected STEP");
    assert!(step_bytes > 0);
    assert!(step_path.exists());
    let _ = std::fs::remove_file(&step_path);
}

#[test]
fn rebuild_with_variables_evaluates_cad_expressions() {
    let mut kernel = OcctKernel::default();
    let mut s = make_rect_sketch(1, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
    refresh_sketch_loops(&mut s);

    let e1 = ExtrudeData {
        id: 2,
        name: "Parametric Extrude".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 1.0,
        depth_expr: Some("box_depth * 2".into()),
        offset_mm: 0.0,
        offset_expr: Some("box_offset + 5".into()),
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s), FeatureNode::Extrude(e1)];
    let variables = vec![
        inventia_math::StudioVariable {
            name: "box_depth".into(),
            expression: "12".into(),
            value_mm: 12.0,
            is_angle: false,
            configurable: false,
        },
        inventia_math::StudioVariable {
            name: "box_offset".into(),
            expression: "3".into(),
            value_mm: 3.0,
            is_angle: false,
            configurable: false,
        },
    ];

    let snap = kernel.rebuild_with_variables(&mut features, None, &variables);
    if let FeatureNode::Extrude(ext) = &features[1] {
        assert_eq!(ext.depth_mm, 24.0);
        assert_eq!(ext.offset_mm, 8.0);
    } else {
        panic!("Expected extrude feature");
    }

    assert_eq!(snap.parts.len(), 1);
    let bounds = snap.parts[0].mesh.bounds.expect("bounds");
    assert!((bounds.min.z - 8.0).abs() < 1e-2, "Expected min.z ~ 8.0, got {}", bounds.min.z);
    assert!((bounds.max.z - 32.0).abs() < 1e-2, "Expected max.z ~ 32.0, got {}", bounds.max.z);
}

#[test]
fn chamfer_on_curved_surfaces_sequential() {
    let mut kernel = OcctKernel::default();
    let mut s1 = SketchData::new(1, "Circle Sketch".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    s1.points = vec![DVec2::ZERO];
    s1.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 15.0 }];
    refresh_sketch_loops(&mut s1);

    let e1 = ExtrudeData {
        id: 2,
        name: "Cylinder Extrude".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 30.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    let snap1 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap1.parts.len(), 1);
    assert!(snap1.parts[0].mesh.edges.len() >= 2);

    let top_edge = snap1.parts[0].mesh.edges[0].clone();
    let bot_edge = snap1.parts[0].mesh.edges[1].clone();

    let p0 = top_edge.points_mm[0];
    let p1 = top_edge.points_mm.last().unwrap();
    let ch1 = ChamferData {
        id: 3,
        name: "Top Chamfer".into(),
        edges: vec![EdgeRef {
            part_id: snap1.parts[0].part_id,
            edge_id: top_edge.edge_id,
            local_edge_index: top_edge.local_edge_index,
            midpoint_mm: [
                0.5 * (p0[0] + p1[0]) as f64,
                0.5 * (p0[1] + p1[1]) as f64,
                0.5 * (p0[2] + p1[2]) as f64,
            ],
            pin: Default::default(),
        }],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 2.0,
        dist2_mm: 2.0,
        flip_direction: false,
    };
    features.push(FeatureNode::Chamfer(ch1));

    let snap2 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap2.parts.len(), 1);
    assert!(snap2.last_error.is_none());

    let bp0 = bot_edge.points_mm[0];
    let bp1 = bot_edge.points_mm.last().unwrap();
    let ch2 = ChamferData {
        id: 4,
        name: "Bottom Chamfer".into(),
        edges: vec![EdgeRef {
            part_id: snap2.parts[0].part_id,
            edge_id: bot_edge.edge_id,
            local_edge_index: bot_edge.local_edge_index,
            midpoint_mm: [
                0.5 * (bp0[0] + bp1[0]) as f64,
                0.5 * (bp0[1] + bp1[1]) as f64,
                0.5 * (bp0[2] + bp1[2]) as f64,
            ],
            pin: Default::default(),
        }],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 2.0,
        dist2_mm: 2.0,
        flip_direction: false,
    };
    features.push(FeatureNode::Chamfer(ch2));

    let snap3 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap3.parts.len(), 1);
    assert!(snap3.last_error.is_none());
    let mass = snap3.parts[0].mass_props;
    assert!(mass.volume_mm3 > 0.0);
}

#[test]
fn sweep_pipe_wire_2d_and_3d_spine() {
    let mut s_profile = make_rect_sketch(1, DVec2::new(-2.0, -2.0), DVec2::new(2.0, 2.0));
    refresh_sketch_loops(&mut s_profile);
    let wire = inventia_kernel::build_exact_wire_for_regions(&s_profile, &[]);
    assert!(!wire.is_empty());

    let profile_frame = inventia_math::PlaneFrame3::from_datum(DatumPlane::Top);
    let path_frame = inventia_math::PlaneFrame3::from_datum(DatumPlane::Front);

    let path_segs = [
        inventia_kernel::occt_ffi::OcctWireSegC {
            kind: 0,
            p0: [0.0, 0.0],
            pmid: [0.0, 0.0],
            p1: [0.0, 50.0],
            c2: [0.0; 2],
        },
        inventia_kernel::occt_ffi::OcctWireSegC {
            kind: 0,
            p0: [0.0, 50.0],
            pmid: [0.0, 0.0],
            p1: [30.0, 50.0],
            c2: [0.0; 2],
        },
    ];

    let swept = inventia_kernel::occt_ffi::OcctShape::sweep_wire_2d(profile_frame, &wire, path_frame, &path_segs)
        .expect("sweep_wire_2d must succeed");
    let mass = swept.compute_mass_props().expect("mass props");
    assert!(mass.volume_mm3 > 100.0);

    let spine_3d = [
        inventia_kernel::occt_ffi::OcctSpineSeg3DC {
            p0: [0.0, 0.0, 0.0],
            p1: [0.0, 0.0, 40.0],
            is_arc: 0,
            mid: [0.0, 0.0, 20.0],
        },
    ];
    let swept_3d = inventia_kernel::occt_ffi::OcctShape::sweep_wire_along_3d_spine(profile_frame, &wire, &spine_3d)
        .expect("sweep_wire_along_3d_spine must succeed");
    let mass_3d = swept_3d.compute_mass_props().expect("mass props 3d");
    assert!(mass_3d.volume_mm3 > 100.0);
}

#[test]
fn custom_axis_revolve_produces_solid() {
    let mut s1 = make_rect_sketch(1, DVec2::new(10.0, -5.0), DVec2::new(20.0, 5.0));
    refresh_sketch_loops(&mut s1);
    let wire = inventia_kernel::build_exact_wire_for_regions(&s1, &[]);
    let frame = inventia_math::PlaneFrame3::from_datum(DatumPlane::Top);
    let extruded = inventia_kernel::occt_ffi::OcctShape::extrude_wire(frame, &wire, 5.0, false)
        .expect("extrude");
    let revolved = extruded
        .revolve_around_axis(
            inventia_math::DVec3::new(0.0, 0.0, 0.0),
            inventia_math::DVec3::Z,
            std::f64::consts::PI,
        )
        .expect("revolve_around_axis");
    let mass = revolved.compute_mass_props().expect("mass");
    assert!(mass.volume_mm3 > 0.0);
}

#[test]
fn broken_modifier_resilience_allows_downstream_features_to_build() {
    let mut kernel = OcctKernel::default();
    let mut s1 = make_rect_sketch(1, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
    refresh_sketch_loops(&mut s1);

    let e1 = ExtrudeData {
        id: 2,
        name: "Box 1".into(),
        sketch_id: 1,
        selected_regions: vec![RegionRef { sketch_id: 1, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 20.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    // Broken fillet referencing non-existent edge
    let broken_fillet = FilletData {
        id: 3,
        name: "Broken Fillet".into(),
        edges: vec![EdgeRef {
            part_id: 1,
            edge_id: 9999,
            local_edge_index: 9999,
            midpoint_mm: [9999.0, 9999.0, 9999.0],
            pin: Default::default(),
        }],
        radius_mm: 5.0,
    };

    let mut s2 = make_rect_sketch(4, DVec2::new(50.0, 50.0), DVec2::new(70.0, 70.0));
    refresh_sketch_loops(&mut s2);

    let e2 = ExtrudeData {
        id: 5,
        name: "Box 2".into(),
        sketch_id: 4,
        selected_regions: vec![RegionRef { sketch_id: 4, region_index: 0, pin: Default::default() }],
        selected_faces: Vec::new(),
        depth_mm: 20.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: false,
    };

    let mut features = vec![
        FeatureNode::Sketch(s1),
        FeatureNode::Extrude(e1),
        FeatureNode::Fillet(broken_fillet),
        FeatureNode::Sketch(s2),
        FeatureNode::Extrude(e2),
    ];

    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    // Because downstream Box 2 exists, broken fillet was skipped and both bodies built!
    assert_eq!(snap.parts.len(), 2);
}

#[test]
fn deterministic_sketch_plane_on_planar_face_with_downstream_remove() {
    let mut kernel = OcctKernel::default();
    // 1. Base block
    let mut s1 = make_rect_sketch(1, DVec2::new(-50.0, -50.0), DVec2::new(50.0, 50.0));
    refresh_sketch_loops(&mut s1);
    let e1 = ExtrudeData {
        id: 2,
        name: "Base Block".into(),
        sketch_id: 1,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 20.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: true,
    };

    let mut features = vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(e1)];
    let snap1 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap1.parts.len(), 1);

    // 2. Sketch on top planar face
    let top_frame = inventia_math::PlaneFrame3::from_origin_normal(
        inventia_math::DVec3::new(0.0, 0.0, 20.0),
        inventia_math::DVec3::Z,
    );
    let mut s2 = SketchData::new(3, "Cut Sketch".into(), SketchPlaneRef::PlanarFace {
        source_face_id: 1,
        frame: top_frame,
        pin: Default::default(),
    });
    s2.points = vec![
        DVec2::new(-10.0, -10.0),
        DVec2::new(10.0, -10.0),
        DVec2::new(10.0, 10.0),
        DVec2::new(-10.0, 10.0),
    ];
    s2.segments = vec![
        SketchSegment { start_idx: 0, end_idx: 1 },
        SketchSegment { start_idx: 1, end_idx: 2 },
        SketchSegment { start_idx: 2, end_idx: 3 },
        SketchSegment { start_idx: 3, end_idx: 0 },
    ];
    refresh_sketch_loops(&mut s2);

    // 3. Remove extrude cutting through the block
    let e2 = ExtrudeData {
        id: 4,
        name: "Cut".into(),
        sketch_id: 3,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm: 25.0,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode: ExtrudeMode::Remove,
        target_parts: Vec::new(),
        merge_all: true,
    };

    features.push(FeatureNode::Sketch(s2));
    features.push(FeatureNode::Extrude(e2));

    // Rebuild 1: cuts through the block
    let snap2 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap2.parts.len(), 1);

    // Capture sketch 2 frame
    let frame_before = match &features[2] {
        FeatureNode::Sketch(s) => match &s.plane {
            SketchPlaneRef::PlanarFace { frame, .. } => *frame,
            _ => panic!("Expected PlanarFace"),
        },
        _ => panic!("Expected Sketch"),
    };

    // Rebuild 2: MUST NOT corrupt frame or shift sketch
    let snap3 = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert_eq!(snap3.parts.len(), 1);

    let frame_after = match &features[2] {
        FeatureNode::Sketch(s) => match &s.plane {
            SketchPlaneRef::PlanarFace { frame, .. } => *frame,
            _ => panic!("Expected PlanarFace"),
        },
        _ => panic!("Expected Sketch"),
    };

    assert!((frame_before.origin - frame_after.origin).length() < 1e-4, "Sketch frame origin must not drift");
    assert!((frame_before.normal - frame_after.normal).length() < 1e-4, "Sketch frame normal must not rotate");
    assert!((frame_before.u_axis - frame_after.u_axis).length() < 1e-4, "Sketch frame u-axis must not rotate");
}

fn extrude_feature(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode, target_parts: Vec<u32>, merge_all: bool) -> ExtrudeData {
    ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        depth_expr: None,
        offset_mm: 0.0,
        offset_expr: None,
        symmetric: false,
        mode,
        target_parts,
        merge_all,
    }
}

/// Re-checking "Merge with all bodies" after a body was picked must merge with every
/// intersecting body, not only the stale `target_parts` selection.
#[test]
fn merge_all_ignores_stale_target_parts() {
    let mut kernel = OcctKernel::default();
    let mut s1 = make_rect_sketch(1, DVec2::new(-20.0, -10.0), DVec2::new(0.0, 10.0));
    refresh_sketch_loops(&mut s1);
    let mut s3 = make_rect_sketch(3, DVec2::new(0.0, -10.0), DVec2::new(20.0, 10.0));
    refresh_sketch_loops(&mut s3);
    let mut s5 = make_rect_sketch(5, DVec2::new(-5.0, -5.0), DVec2::new(5.0, 5.0));
    refresh_sketch_loops(&mut s5);
    let mut features = vec![
        FeatureNode::Sketch(s1),
        FeatureNode::Extrude(extrude_feature(2, 1, 10.0, ExtrudeMode::New, Vec::new(), false)),
        FeatureNode::Sketch(s3),
        FeatureNode::Extrude(extrude_feature(4, 3, 10.0, ExtrudeMode::New, Vec::new(), false)),
        FeatureNode::Sketch(s5),
        FeatureNode::Extrude(extrude_feature(6, 5, 15.0, ExtrudeMode::Add, vec![1], true)),
    ];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("merge rebuild");
    assert_eq!(out.parts.len(), 1, "merge_all must fuse the tool with both touching bodies");
    let vol = out.parts[0].mass_props.volume_mm3;
    let expected = 40.0 * 20.0 * 10.0 + 10.0 * 10.0 * 5.0;
    assert!((vol - expected).abs() < 1.0, "fused volume {vol} != {expected}");

    // Without merge_all the explicit selection is honoured: only body 1 takes the tool.
    if let FeatureNode::Extrude(e) = &mut features[5] {
        e.merge_all = false;
    }
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("target rebuild");
    assert_eq!(out.parts.len(), 2, "explicit target_parts must only merge into body 1");
}

/// A failing later feature must never block earlier features from updating. The rebuild
/// keeps every feature before (and after) the failure and reports the failure separately.
#[test]
fn failing_later_feature_does_not_freeze_earlier_edits() {
    let mut kernel = OcctKernel::default();
    let mut s1 = make_rect_sketch(1, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
    refresh_sketch_loops(&mut s1);
    // Build once without the chamfer to pick a real top edge.
    let mut features = vec![
        FeatureNode::Sketch(s1),
        FeatureNode::Extrude(extrude_feature(2, 1, 10.0, ExtrudeMode::New, Vec::new(), true)),
    ];
    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
    let top = snap.parts[0]
        .mesh
        .edges
        .iter()
        .find(|e| e.points_mm.iter().all(|p| (p[2] - 10.0).abs() < 1e-3))
        .expect("top edge")
        .clone();
    let a = top.points_mm[0];
    let b = *top.points_mm.last().unwrap();
    features.push(FeatureNode::Chamfer(ChamferData {
        id: 3,
        name: "Bad Chamfer".into(),
        edges: vec![EdgeRef {
            part_id: 1,
            edge_id: top.edge_id,
            local_edge_index: top.local_edge_index,
            midpoint_mm: [0.5 * (a[0] + b[0]) as f64, 0.5 * (a[1] + b[1]) as f64, 0.5 * (a[2] + b[2]) as f64],
            pin: Default::default(),
        }],
        mode: ChamferMode::EqualDistance,
        dist1_mm: 500.0,
        dist2_mm: 500.0,
        flip_direction: false,
    }));

    let max_z = |snap: &inventia_protocol::DocumentSnapshot| snap.parts[0].mesh.bounds.expect("bounds").max.z;
    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert!(snap.last_error.as_deref().is_some_and(|e| e.contains("Bad Chamfer")), "{:?}", snap.last_error);
    assert_eq!(snap.parts.len(), 1, "features before the failing chamfer still build");
    assert!((max_z(&snap) - 10.0).abs() < 1e-3);

    // Edit Feature 2 (Extrude depth): the new depth must show up despite the failing chamfer.
    if let FeatureNode::Extrude(e) = &mut features[1] {
        e.depth_mm = 25.0;
    }
    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert!(snap.last_error.is_some(), "the chamfer failure is still reported");
    assert_eq!(snap.parts.len(), 1);
    assert!((max_z(&snap) - 25.0).abs() < 1e-3, "edited extrude depth applied, got {}", max_z(&snap));

    // Edit Feature 1 (Sketch): a wider profile must show up too.
    if let FeatureNode::Sketch(s) = &mut features[0] {
        s.points[1].x = 30.0;
        s.points[2].x = 30.0;
        refresh_sketch_loops(s);
    }
    let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
    assert!(snap.last_error.is_some());
    let bounds = snap.parts[0].mesh.bounds.expect("bounds");
    assert!((bounds.max.x - 30.0).abs() < 1e-3, "edited sketch applied, got max.x {}", bounds.max.x);

    // The trait rebuild reports the failure per feature instead of failing the whole rebuild.
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("partial rebuild is Ok");
    assert_eq!(out.feature_errors.len(), 1);
    assert_eq!(out.feature_errors[0].feature_id, 3);
}

fn make_circle_sketch(id: FeatureId, center: DVec2, radius_mm: f64) -> SketchData {
    let mut s = SketchData::new(id, format!("Circle {id}"), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![center];
    s.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm }];
    refresh_sketch_loops(&mut s);
    s
}

/// Small holes in a many-part scene (adaptive, coarse deflection) keep exact circular edges:
/// every circular edge is sampled with >= 24 points and owns exactly one centre mate reference.
#[test]
fn small_hole_edges_stay_circular_in_adaptive_multi_part_scene() {
    let mut kernel = OcctKernel::default();
    // A large plate (coarse adaptive deflection) with a 3 mm hole through it.
    let mut features = vec![
        FeatureNode::Sketch(make_rect_sketch(1, DVec2::new(-300.0, -300.0), DVec2::new(300.0, 300.0))),
        FeatureNode::Extrude(extrude_feature(2, 1, 3.0, ExtrudeMode::New, Vec::new(), true)),
        FeatureNode::Sketch(make_circle_sketch(3, DVec2::ZERO, 1.5)),
        FeatureNode::Extrude(extrude_feature(4, 3, 3.0, ExtrudeMode::Remove, Vec::new(), true)),
    ];
    // Nine more bodies so the rebuild uses adaptive tessellation (> 8 parts).
    for k in 0..9u64 {
        let id = 10 + 2 * k;
        let x = 400.0 + 20.0 * k as f64;
        let mut s = make_rect_sketch(id, DVec2::new(x, 0.0), DVec2::new(x + 10.0, 10.0));
        refresh_sketch_loops(&mut s);
        features.push(FeatureNode::Sketch(s));
        features.push(FeatureNode::Extrude(extrude_feature(id + 1, id, 5.0, ExtrudeMode::New, Vec::new(), false)));
    }
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("multi-part rebuild");
    assert_eq!(out.parts.len(), 10);
    let plate = out.parts.iter().find(|p| p.part_id == 1).expect("plate");

    let on_hole = |p: &[f32; 3]| ((p[0] * p[0] + p[1] * p[1]).sqrt() - 1.5).abs() < 1e-3;
    let hole_edges: Vec<_> = plate.mesh.edges.iter().filter(|e| e.points_mm.len() > 2 && e.points_mm.iter().all(on_hole)).collect();
    assert_eq!(hole_edges.len(), 2, "top and bottom hole circles");
    for e in &hole_edges {
        assert!(e.points_mm.len() >= 24, "circular edge sampled with only {} points", e.points_mm.len());
        let z = e.points_mm[0][2] as f64;
        let at_center = plate
            .mate_references
            .iter()
            .filter(|c| {
                let o = c.frame.origin_local_mm;
                o[0].abs() < 1e-3 && o[1].abs() < 1e-3 && (o[2] - z).abs() < 1e-3
            })
            .count();
        assert_eq!(at_center, 1, "exactly one centre connector for the circle at z = {z}");
    }
    // The hole is one exact cylinder face, not polygon facets.
    let cyl = plate.mesh.faces.iter().filter(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { .. })).count();
    assert_eq!(cyl, 1);
}

/// Geometry imprinted from a host face into a sketch keeps exact circles. Extruding the
/// imprinted hole region must give an exact cylinder, not a polygonal prism.
#[test]
fn imprinted_hole_edge_extrudes_to_exact_cylinder() {
    let mut kernel = OcctKernel::default();
    let mut plate = make_rect_sketch(1, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0));
    refresh_sketch_loops(&mut plate);
    let mut features = vec![
        FeatureNode::Sketch(plate),
        FeatureNode::Extrude(extrude_feature(2, 1, 10.0, ExtrudeMode::New, Vec::new(), true)),
        FeatureNode::Sketch(make_circle_sketch(3, DVec2::ZERO, 5.0)),
        FeatureNode::Extrude(extrude_feature(4, 3, 10.0, ExtrudeMode::Remove, Vec::new(), true)),
    ];
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("plate with hole");
    let top_face = out.parts[0]
        .mesh
        .faces
        .iter()
        .find(|f| matches!(f.kind, FaceSurfaceKind::Plane { origin, normal } if normal.z > 0.99 && (origin.z - 10.0).abs() < 1e-6))
        .expect("top face")
        .face_id;

    // A sketch on the top face with no own geometry: everything comes from imprinting.
    let frame = inventia_math::PlaneFrame3::from_origin_normal(inventia_math::DVec3::new(0.0, 0.0, 10.0), inventia_math::DVec3::Z);
    let on_face = SketchData::new(5, "On Face".into(), SketchPlaneRef::PlanarFace { source_face_id: top_face, frame, pin: Default::default() });
    assert!(on_face.imprint_face());
    features.push(FeatureNode::Sketch(on_face));
    kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("imprint sketch");
    let FeatureNode::Sketch(sk) = &features[4] else { panic!("sketch") };
    assert!(sk.points.is_empty() && sk.curves.is_empty(), "imprinting must not write host geometry into the stored sketch");
    let hole_region = sk
        .regions
        .iter()
        .find(|r| r.holes_ccw.is_empty() && r.outer_ccw.iter().all(|p| (p.length() - 5.0).abs() < 1e-2))
        .expect("imprinted hole region")
        .index;

    let mut boss = extrude_feature(6, 5, 5.0, ExtrudeMode::New, Vec::new(), false);
    boss.selected_regions = vec![RegionRef { sketch_id: 5, region_index: hole_region, pin: Default::default() }];
    features.push(FeatureNode::Extrude(boss));
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("extrude imprinted region");
    assert!(out.feature_errors.is_empty(), "{:?}", out.feature_errors);
    assert_eq!(out.parts.len(), 2);
    let pin = &out.parts[1];
    let cyl: Vec<_> = pin.mesh.faces.iter().filter_map(|f| match f.kind {
        FaceSurfaceKind::Cylinder { radius_mm, .. } => Some(radius_mm),
        _ => None,
    }).collect();
    assert_eq!(cyl.len(), 1, "one exact cylinder face, got {:?}", pin.mesh.faces.iter().map(|f| f.kind).collect::<Vec<_>>());
    assert!((cyl[0] - 5.0).abs() < 1e-4, "radius {}", cyl[0]);
    assert_eq!(pin.mesh.faces.len(), 3, "cylinder + two caps, no polygon facets");
}

/// Chamfering a hole by as much as (or more than) the plate thickness works:
/// the chamfer runs through the plate and the far opening grows instead of failing.
#[test]
fn hole_chamfer_at_or_beyond_plate_thickness() {
    let base = || {
        let mut plate = make_rect_sketch(1, DVec2::new(-10.0, -10.0), DVec2::new(10.0, 10.0));
        refresh_sketch_loops(&mut plate);
        vec![
            FeatureNode::Sketch(plate),
            FeatureNode::Extrude(extrude_feature(2, 1, 3.0, ExtrudeMode::New, Vec::new(), true)),
            FeatureNode::Sketch(make_circle_sketch(3, DVec2::ZERO, 1.5)),
            FeatureNode::Extrude(extrude_feature(4, 3, 3.0, ExtrudeMode::Remove, Vec::new(), true)),
        ]
    };
    let radial = |p: &[f32; 3]| f64::from((p[0] * p[0] + p[1] * p[1]).sqrt());
    for (dist, bottom_r) in [(3.0, 1.5), (4.0, 2.5)] {
        let mut kernel = OcctKernel::default();
        let mut features = base();
        let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
        assert!(snap.last_error.is_none(), "{:?}", snap.last_error);
        let plate_volume = snap.parts[0].mass_props.volume_mm3;
        let top_hole = snap.parts[0]
            .mesh
            .edges
            .iter()
            .find(|e| e.points_mm.len() > 2 && e.points_mm.iter().all(|p| (radial(p) - 1.5).abs() < 1e-3 && (p[2] - 3.0).abs() < 1e-3))
            .expect("top hole edge")
            .clone();
        let p = top_hole.points_mm[top_hole.points_mm.len() / 2];
        features.push(FeatureNode::Chamfer(ChamferData {
            id: 5,
            name: "Hole Chamfer".into(),
            edges: vec![EdgeRef {
                part_id: 1,
                edge_id: top_hole.edge_id,
                local_edge_index: top_hole.local_edge_index,
                midpoint_mm: [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])],
                pin: Default::default(),
            }],
            mode: ChamferMode::EqualDistance,
            dist1_mm: dist,
            dist2_mm: dist,
            flip_direction: false,
        }));
        let snap = kernel.rebuild_with_variables(&mut features, None, &[]);
        assert!(snap.last_error.is_none(), "{dist} mm chamfer: {:?}", snap.last_error);
        assert_eq!(snap.parts.len(), 1);
        let part = &snap.parts[0];

        // Cut region is a cone frustum: r(z) = 1.5 + dist - z (45 degrees), clipped to the plate.
        let (r_bot, r_top) = (bottom_r, 1.5 + dist);
        let removed = std::f64::consts::PI * 3.0 / 3.0 * (r_top * r_top + r_top * r_bot + r_bot * r_bot);
        let expected = 20.0 * 20.0 * 3.0 - removed;
        let vol = part.mass_props.volume_mm3;
        assert!(vol < plate_volume, "{dist} mm chamfer must remove material");
        assert!((vol - expected).abs() < 0.5, "{dist} mm chamfer volume {vol}, expected {expected}");

        let bottom_open = part
            .mesh
            .edges
            .iter()
            .filter(|e| e.points_mm.len() > 2 && e.points_mm.iter().all(|p| p[2].abs() < 1e-3))
            .map(|e| radial(&e.points_mm[0]))
            .filter(|r| *r < 9.0)
            .fold(0.0, f64::max);
        assert!((bottom_open - bottom_r).abs() < 1e-2, "{dist} mm chamfer bottom opening {bottom_open}, expected {bottom_r}");
        assert!(
            !part.mesh.faces.iter().any(|f| matches!(f.kind, FaceSurfaceKind::Cylinder { .. })),
            "the chamfer consumes the whole hole wall"
        );
    }
}
