//! Exact hidden-line projection of parts for drawing views, and DXF / PDF sheet export.

use inventia_kernel::drawing::{
    PlacedView, ProjectedView, ViewCurve, export_sheet_dxf, export_sheet_pdf, pdf_text_literal, sheet_to_dxf, sheet_to_pdf,
};
use inventia_kernel::{CadKernel, OcctKernel, PartOverrides};
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{
    DrawingDimension, DrawingDimensionKind, DrawingSheet, DrawingView, DrawingViewDirection, DrawingViewSource, ExtrudeData, ExtrudeMode, FeatureId,
    FeatureNode, SketchData, SketchPlaneRef,
};

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, symmetric: bool, mode: ExtrudeMode) -> ExtrudeData {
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
        symmetric,
        mode,
        target_parts: Vec::new(),
        merge_all: true,
    }
}

/// 40 x 20 x 10 block (x -20..20, y -10..10, z 0..10) with a r = 4 through hole on the Z axis.
fn block_with_hole() -> OcctKernel {
    let mut block = SketchData::new(1, "Block".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    block.points = vec![DVec2::new(-20.0, -10.0), DVec2::new(20.0, -10.0), DVec2::new(20.0, 10.0), DVec2::new(-20.0, 10.0)];
    block.curves = (0..4u32).map(|i| SketchCurve::Line { id: i + 1, start_idx: i as usize, end_idx: ((i + 1) % 4) as usize }).collect();
    block.recompute_loops();
    let mut hole = SketchData::new(3, "Hole".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    hole.points = vec![DVec2::ZERO];
    hole.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 4.0 }];
    hole.recompute_loops();
    let mut features = vec![
        FeatureNode::Sketch(block),
        FeatureNode::Extrude(extrude(2, 1, 10.0, false, ExtrudeMode::New)),
        FeatureNode::Sketch(hole),
        FeatureNode::Extrude(extrude(4, 3, 30.0, true, ExtrudeMode::Remove)),
    ];
    let mut kernel = OcctKernel::default();
    let out = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("rebuild");
    assert_eq!(out.parts.len(), 1);
    kernel
}

fn assert_bounds(b: Option<(DVec2, DVec2)>, min: [f64; 2], max: [f64; 2], what: &str) {
    let (lo, hi) = b.unwrap_or_else(|| panic!("{what}: no edges"));
    let ok = (lo.x - min[0]).abs() < 1e-4 && (lo.y - min[1]).abs() < 1e-4 && (hi.x - max[0]).abs() < 1e-4 && (hi.y - max[1]).abs() < 1e-4;
    assert!(ok, "{what}: bounds {lo:?}..{hi:?}, expected {min:?}..{max:?}");
}

fn no_polylines(v: &ProjectedView) -> bool {
    v.visible.iter().chain(v.hidden.iter()).all(|c| !matches!(c, ViewCurve::Polyline(_)))
}

fn views(kernel: &OcctKernel) -> [(DrawingViewDirection, ProjectedView); 4] {
    [DrawingViewDirection::Front, DrawingViewDirection::Top, DrawingViewDirection::Right, DrawingViewDirection::Iso]
        .map(|d| (d, kernel.project_parts(&[], d).expect("projection")))
}

#[test]
fn standard_views_project_visible_and_hidden_edges_with_exact_circles() {
    let kernel = block_with_hole();
    let [(_, front), (_, top), (_, right), (_, iso)] = views(&kernel);

    // Front (looking +Y): x = world X, y = world Z. The hole is hidden: two lines at x = +-4.
    assert_bounds(front.visible_bounds(), [-20.0, 0.0], [20.0, 10.0], "front visible");
    assert_bounds(front.hidden_bounds(), [-4.0, 0.0], [4.0, 10.0], "front hidden");
    assert!(no_polylines(&front), "front: lines only: {front:?}");

    // Top (looking -Z): x = world X, y = world Y. The hole rim is an exact visible circle.
    assert_bounds(top.visible_bounds(), [-20.0, -10.0], [20.0, 10.0], "top visible");
    let circles: Vec<_> = top
        .visible
        .iter()
        .filter_map(|c| match c {
            ViewCurve::Circle { center, radius } => Some((*center, *radius)),
            _ => None,
        })
        .collect();
    assert!(!circles.is_empty(), "top: the hole stays an exact circle, got {:?}", top.visible);
    assert!(circles.iter().all(|(c, r)| c.length() < 1e-6 && (r - 4.0).abs() < 1e-9));
    assert!(no_polylines(&top), "top: lines and circles only");

    // Right (looking -X): x = world Y, y = world Z.
    assert_bounds(right.visible_bounds(), [-10.0, 0.0], [10.0, 10.0], "right visible");
    assert_bounds(right.hidden_bounds(), [-4.0, 0.0], [4.0, 10.0], "right hidden");

    // Iso from (1, -1, 1): width (40 + 20) / sqrt 2, height 80 / sqrt 6.
    let (lo, hi) = iso.visible_bounds().expect("iso edges");
    let size = hi - lo;
    assert!((size.x - 60.0 / 2f64.sqrt()).abs() < 1e-3, "iso width {}", size.x);
    assert!((size.y - 80.0 / 6f64.sqrt()).abs() < 1e-3, "iso height {}", size.y);
    assert!(!iso.hidden.is_empty(), "iso: hidden back edges");

    // Deterministic.
    assert_eq!(kernel.project_parts(&[], DrawingViewDirection::Top).unwrap(), top);
}

#[test]
fn sheet_of_views_exports_to_dxf_and_vector_pdf() {
    let kernel = block_with_hole();
    let sheet = DrawingSheet::default(); // A3 landscape, 420 x 297
    let positions = [[100.0, 200.0], [100.0, 100.0], [220.0, 200.0], [320.0, 120.0]];
    let placed: Vec<PlacedView> = views(&kernel)
        .into_iter()
        .zip(positions)
        .enumerate()
        .map(|(i, ((direction, projection), position_mm))| {
            let view = DrawingView {
                id: i as u64 + 1,
                name: format!("{direction:?}"),
                source: DrawingViewSource::Part { tab_id: 1, part_id: 1 },
                direction,
                scale: 2.0,
                position_mm,
            };
            PlacedView::new(&view, projection)
        })
        .collect();

    // Placement: the top view's circle lands at its position, scaled.
    let (top_vis, _) = placed[1].sheet_curves();
    assert!(top_vis.iter().any(|c| matches!(c, ViewCurve::Circle { center, radius } if (*center - DVec2::new(100.0, 100.0)).length() < 1e-9 && (radius - 8.0).abs() < 1e-9)));

    let dxf = sheet_to_dxf(&sheet, &placed, &[]).expect("dxf");
    assert!(dxf.starts_with("0\nSECTION\n2\nHEADER\n") && dxf.ends_with("0\nEOF\n"));
    assert!(dxf.contains("0\nCIRCLE\n8\nVISIBLE\n"), "exact circle entity");
    assert!(dxf.contains("0\nLINE\n8\nHIDDEN\n"), "hidden edges on the dashed layer");
    assert!(dxf.contains("2\nHIDDEN\n70\n0\n3\nHidden"), "dashed linetype defined");

    let pdf = sheet_to_pdf(&sheet, &placed, &[]).expect("pdf");
    let text = String::from_utf8_lossy(&pdf);
    assert!(text.starts_with("%PDF-1.4") && text.trim_end().ends_with("%%EOF"));
    assert!(text.contains("/MediaBox [0 0 1190.5512 841.8898]"), "A3 landscape page");
    assert!(text.contains(" c\n"), "circles drawn as vector Bezier curves");
    assert!(text.contains("[2 1] 0 d"), "dashed hidden lines");
    let startxref: usize = text.rsplit("startxref\n").next().unwrap().lines().next().unwrap().parse().unwrap();
    let xref = std::str::from_utf8(&pdf[startxref..]).expect("ascii xref");
    assert!(xref.starts_with("xref\n0 5\n"), "xref offset points at the table");
    for (i, line) in xref.lines().skip(3).take(4).enumerate() {
        let off: usize = line[..10].parse().unwrap();
        assert!(pdf[off..].starts_with(format!("{} 0 obj", i + 1).as_bytes()), "xref entry {}", i + 1);
    }

    let dir = std::env::temp_dir().join(format!("inventia_drawing_{}", std::process::id()));
    let dxf_bytes = export_sheet_dxf(&dir.join("sheet.dxf"), &sheet, &placed, &[]).expect("write dxf");
    let pdf_bytes = export_sheet_pdf(&dir.join("sheet.pdf"), &sheet, &placed, &[]).expect("write pdf");
    assert_eq!(dxf_bytes, dxf.len());
    assert_eq!(pdf_bytes, pdf.len());
    assert_eq!(std::fs::read(dir.join("sheet.pdf")).unwrap(), pdf);
    let _ = std::fs::remove_dir_all(dir);
}

/// Exported sheets carry text: every view name and every dimension value with its
/// tolerance, as DXF `TEXT` entities and as PDF text.
#[test]
fn exported_sheets_write_view_names_and_toleranced_dimension_texts() {
    let kernel = block_with_hole();
    let dim = |id: u32, text: &str, tol: Option<&str>, label: [f64; 2]| DrawingDimension {
        sketch_id: 1,
        dimension_id: id,
        kind: DrawingDimensionKind::Linear,
        a: [-20.0, 0.0],
        b: [20.0, 0.0],
        direction: [1.0, 0.0],
        label_pos: label,
        value: 40.0,
        text: text.into(),
        tolerance: tol.map(str::to_string),
    };
    let front_dims = vec![dim(100, "40", Some("±0.1"), [0.0, 15.0]), dim(101, "10", None, [25.0, 5.0])];
    let top_dims = vec![dim(102, "Ø8", Some("+0.2/-0"), [10.0, 10.0])];
    let make = |id: u64, name: &str, direction, position_mm, dims: &[DrawingDimension]| {
        let view = DrawingView { id, name: name.into(), source: DrawingViewSource::Part { tab_id: 1, part_id: 1 }, direction, scale: 2.0, position_mm };
        PlacedView::new(&view, kernel.project_parts(&[], direction).expect("projection")).with_dimensions(dims)
    };
    let placed = vec![
        make(1, "Front View", DrawingViewDirection::Front, [100.0, 200.0], &front_dims),
        make(2, "Top (Section)", DrawingViewDirection::Top, [100.0, 80.0], &top_dims),
    ];
    let expected = ["Front View", "40 ±0.1", "10", "Top (Section)", "Ø8 +0.2/-0"];

    // Sheet texts: names centred below their views, dimension labels placed like the curves.
    let texts: Vec<_> = placed.iter().flat_map(PlacedView::sheet_texts).collect();
    assert_eq!(texts.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), expected);
    let front_name = &texts[0];
    assert!((front_name.anchor.x - 100.0).abs() < 1e-6 && front_name.anchor.y < 200.0, "name below the front view: {front_name:?}");
    assert!((texts[1].anchor - DVec2::new(100.0, 230.0)).length() < 1e-9, "label at position + scale * label_pos");

    let dxf = sheet_to_dxf(&DrawingSheet::default(), &placed, &[]).expect("dxf");
    assert!(dxf.contains("0\nLAYER\n2\nTEXT\n"), "TEXT layer defined");
    let dxf_texts: Vec<&str> = dxf.split("0\nTEXT\n8\nTEXT\n").skip(1).map(|e| e.split("\n1\n").nth(1).unwrap().lines().next().unwrap()).collect();
    assert_eq!(dxf_texts, ["Front View", "40 %%p0.1", "10", "Top (Section)", "%%c8 +0.2/-0"], "one TEXT entity per name and dimension");

    let pdf = sheet_to_pdf(&DrawingSheet::default(), &placed, &[]).expect("pdf");
    let pdf = String::from_utf8_lossy(&pdf);
    assert!(pdf.contains("/BaseFont /Helvetica /Encoding /WinAnsiEncoding"), "standard font resource");
    for s in expected {
        let literal = format!("({}) Tj", pdf_text_literal(s));
        assert!(pdf.contains(&literal), "PDF shows {s:?} as {literal}");
    }
    assert_eq!(pdf_text_literal("40 ±0.1"), "40 \\2610.1");
    assert_eq!(pdf_text_literal("Top (Section)"), "Top \\(Section\\)");
}

#[test]
fn face_on_arcs_stay_exact_arcs_with_the_right_sweep() {
    // D shape: diameter on the x axis, upper half-circle r = 10, extruded 5 mm.
    let mut d = SketchData::new(1, "D".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    d.points = vec![DVec2::ZERO, DVec2::new(10.0, 0.0), DVec2::new(-10.0, 0.0)];
    d.curves = vec![
        SketchCurve::Arc { id: 1, center_idx: 0, start_idx: 1, end_idx: 2, ccw: true },
        SketchCurve::Line { id: 2, start_idx: 2, end_idx: 1 },
    ];
    d.recompute_loops();
    let mut features = vec![FeatureNode::Sketch(d), FeatureNode::Extrude(extrude(2, 1, 5.0, false, ExtrudeMode::New))];
    let mut kernel = OcctKernel::default();
    kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("rebuild");

    let top = kernel.project_parts(&[], DrawingViewDirection::Top).expect("top");
    assert_bounds(top.visible_bounds(), [-10.0, 0.0], [10.0, 10.0], "top visible");
    let arcs: Vec<_> = top.visible.iter().filter(|c| matches!(c, ViewCurve::Arc { .. })).collect();
    assert_eq!(arcs.len(), 1, "one exact arc: {:?}", top.visible);
    let ViewCurve::Arc { center, radius, start_rad, end_rad } = arcs[0] else { unreachable!() };
    assert!(center.length() < 1e-9 && (radius - 10.0).abs() < 1e-9);
    assert!((end_rad - start_rad - std::f64::consts::PI).abs() < 1e-9, "half circle sweep");
    assert!(start_rad.sin() > -1e-9 && ((start_rad + end_rad) * 0.5).sin() > 0.99, "upper half: {start_rad}..{end_rad}");
    assert!(no_polylines(&top));

    let dxf = sheet_to_dxf(&DrawingSheet::default(), &[PlacedView { projection: top, scale: 1.0, position_mm: [50.0, 50.0], name: String::new(), texts: Vec::new() }], &[]).unwrap();
    assert!(dxf.contains("0\nARC\n8\nVISIBLE\n10\n50.000000\n20\n50.000000\n30\n0.0\n40\n10.000000\n50\n0.000000\n51\n180.000000\n"), "{dxf}");
}

/// Lengths of the visible and hidden lines, without telling curve kinds apart.
fn lengths(v: &ProjectedView) -> [f64; 2] {
    let of = |c: &ViewCurve| match c {
        ViewCurve::Line { a, b } => (*b - *a).length(),
        ViewCurve::Circle { radius, .. } => std::f64::consts::TAU * radius,
        ViewCurve::Arc { radius, start_rad, end_rad, .. } => radius * (end_rad - start_rad),
        ViewCurve::Polyline(p) => p.windows(2).map(|w| (w[1] - w[0]).length()).sum(),
    };
    [&v.visible, &v.hidden].map(|l| l.iter().map(of).sum())
}

#[test]
fn the_projection_of_a_mesh_shows_the_same_as_the_exact_one() {
    use inventia_kernel::mesh_view::{PlacedMesh, project_meshes};
    let kernel = block_with_hole();
    let body = kernel.cached_bodies[0].3.tessellate(0.05, 0.1).expect("mesh");
    let mesh = PlacedMesh { mesh: &body, rotation: glam::DQuat::IDENTITY, translation: glam::DVec3::ZERO };
    for (direction, exact) in views(&kernel) {
        let (toward, up) = direction.view_axes();
        let v = project_meshes(&[&mesh], glam::DVec3::from_array(toward), glam::DVec3::from_array(up)).expect("projection");
        let ([ev, eh], [mv, mh]) = (lengths(&exact), lengths(&v));
        assert!((ev - mv).abs() < 0.01 * ev, "{direction:?} visible: exact {ev}, mesh {mv}\n{:#?}\n{:#?}", exact.visible, v.visible);
        assert!((eh - mh).abs() < 0.02 * (eh + ev), "{direction:?} hidden: exact {eh}, mesh {mh}\n{:#?}\n{:#?}", exact.hidden, v.hidden);
        if direction == DrawingViewDirection::Top {
            assert!(v.visible.iter().any(|c| matches!(c, ViewCurve::Circle { radius, .. } if (radius - 4.0).abs() < 1e-3)), "a circle stays one: {:?}", v.visible);
        }
    }
}

/// Points of a curve.
fn points(c: &ViewCurve) -> Vec<DVec2> {
    let round = |center: DVec2, r: f64, from: f64, to: f64| (0..=200).map(|i| center + DVec2::from_angle(from + (to - from) * f64::from(i) / 200.0) * r).collect();
    match c {
        ViewCurve::Line { a, b } => (0..=20).map(|i| a.lerp(*b, f64::from(i) / 20.0)).collect(),
        ViewCurve::Circle { center, radius } => round(*center, *radius, 0.0, std::f64::consts::TAU),
        ViewCurve::Arc { center, radius, start_rad, end_rad } => round(*center, *radius, *start_rad, *end_rad),
        ViewCurve::Polyline(p) => p.clone(),
    }
}

/// How far a line of `of` gets from every line of `from`.
fn farthest(of: &[ViewCurve], from: &[ViewCurve]) -> f64 {
    let lines: Vec<Vec<DVec2>> = from.iter().map(points).collect();
    let near = |p: DVec2| {
        let to = |w: &[DVec2]| {
            let d = w[1] - w[0];
            (w[0] + d * ((p - w[0]).dot(d) / d.length_squared().max(1e-18)).clamp(0.0, 1.0) - p).length()
        };
        lines.iter().flat_map(|l| l.windows(2).map(to)).fold(f64::INFINITY, f64::min)
    };
    of.iter().flat_map(points).map(near).fold(0.0, f64::max)
}

/// Rounded edges: no line where the round part begins, except where it is the outline.
#[test]
fn rounded_edges_look_the_same_from_the_mesh() {
    use inventia_kernel::mesh_view::{PlacedMesh, project_meshes};
    let kernel = block_with_hole();
    let block = &kernel.cached_bodies[0].3;
    let mesh = block.tessellate(0.05, 0.1).expect("mesh");
    let edges: Vec<inventia_protocol::EdgeRef> = mesh
        .edges
        .iter()
        .filter(|e| e.points_mm.len() == 2 && e.points_mm.iter().any(|p| p[2] > 5.0))
        .map(|e| {
            let (a, b) = (e.points_mm[0], e.points_mm[1]);
            inventia_protocol::EdgeRef {
                part_id: e.part_id,
                edge_id: e.edge_id,
                local_edge_index: e.local_edge_index,
                midpoint_mm: std::array::from_fn(|i| 0.5 * f64::from(a[i] + b[i])),
                pin: Default::default(),
            }
        })
        .collect();
    assert_eq!(edges.len(), 8, "four upright edges and four on top");
    let (round, problem) = block.fillet_edges(&edges, 2.0, 77).expect("fillet");
    assert!(problem.is_none(), "{problem:?}");
    let mesh = round.tessellate(0.02, 0.1).expect("mesh");
    let mesh = PlacedMesh { mesh: &mesh, rotation: glam::DQuat::IDENTITY, translation: glam::DVec3::ZERO };
    for direction in [DrawingViewDirection::Front, DrawingViewDirection::Top, DrawingViewDirection::Right, DrawingViewDirection::Iso] {
        let (toward, up) = direction.view_axes();
        let exact = inventia_kernel::drawing::project_shapes(&[&round], direction).expect("exact");
        let v = project_meshes(&[&mesh], glam::DVec3::from_array(toward), glam::DVec3::from_array(up)).expect("projection");
        let (extra, missing) = (farthest(&v.visible, &exact.visible), farthest(&exact.visible, &v.visible));
        assert!(extra < 0.05, "{direction:?}: a line {extra} mm from any true one");
        assert!(missing < 0.05, "{direction:?}: a line is missing, {missing} mm from any drawn one");
    }
}

#[test]
fn a_body_in_front_hides_the_one_behind() {
    use inventia_kernel::mesh_view::{PlacedMesh, project_meshes};
    let kernel = block_with_hole();
    let mesh = kernel.cached_bodies[0].3.tessellate(0.05, 0.1).expect("mesh");
    let at = |y: f64| PlacedMesh { mesh: &mesh, rotation: glam::DQuat::IDENTITY, translation: glam::DVec3::new(10.0, y, 0.0) };
    let (toward, up) = DrawingViewDirection::Front.view_axes();
    let (toward, up) = (glam::DVec3::from_array(toward), glam::DVec3::from_array(up));
    let one = lengths(&project_meshes(&[&at(0.0)], toward, up).unwrap());
    let both = lengths(&project_meshes(&[&at(0.0), &at(100.0)], toward, up).unwrap());
    assert!((one[0] - both[0]).abs() < 1e-3, "nothing of the second body shows: {one:?} {both:?}");
    // Moved aside by half its length, half of it shows: two edges of 20 and one side of 10.
    let aside = PlacedMesh { mesh: &mesh, rotation: glam::DQuat::IDENTITY, translation: glam::DVec3::new(30.0, 100.0, 0.0) };
    let both = lengths(&project_meshes(&[&at(0.0), &aside], toward, up).unwrap());
    assert!((both[0] - one[0] - 50.0).abs() < 0.01, "{one:?} {both:?}");
}

#[test]
fn notes_start_at_the_left_and_go_down_line_by_line() {
    use inventia_protocol::drawing::{LINE_PITCH_MM, text_width_mm, wrap_text};
    let text = wrap_text("1. Break all sharp edges by 0.3 mm unless noted\n2. Material 2024-T3", 60.0);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.join(" "), "1. Break all sharp edges by 0.3 mm unless noted 2. Material 2024-T3");
    assert!(lines.len() >= 3 && lines.iter().all(|l| text_width_mm(l) <= 60.0) && lines.contains(&"2. Material 2024-T3"), "{lines:?}");
    let note = inventia_protocol::DrawingAnnotationGeometry { id: 1, text: Some(([15.0, 40.0], text.clone())), left: true, ..Default::default() };
    let pdf = String::from_utf8_lossy(&sheet_to_pdf(&DrawingSheet::default(), &[], std::slice::from_ref(&note)).unwrap()).into_owned();
    let dxf = sheet_to_dxf(&DrawingSheet::default(), &[], &[note]).unwrap();
    for (i, line) in lines.iter().enumerate() {
        let y = 40.0 - i as f64 * LINE_PITCH_MM;
        assert!(pdf.contains(&format!("15.0000 {y:.4} Td ({line}) Tj")), "{line}\n{pdf}");
        assert!(dxf.contains(&format!("1\n{line}\n72\n0\n")), "{line}");
    }
}
