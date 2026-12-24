//! Drawing tabs evaluate their views: projected 2D geometry in the snapshot, the
//! driving sketch dimensions visible in each view with their tolerance text, re-evaluation
//! after a part edit, and DXF / PDF sheet export.

use inventia_kernel::refresh_sketch_loops;
use inventia_math::assembly_solver::MateAnchorKind;
use inventia_math::{DVec2, DatumPlane, DimensionKind, SketchConstraint, SketchCurve};
use inventia_protocol::{
    DrawingAnnotation, DrawingAnnotationKind, DrawingMeasure, DrawingSnap,
    ClientRequest, DocumentSnapshot, DrawingCurve, DrawingDimensionKind, DrawingExportFormat, DrawingView, DrawingViewDirection,
    DrawingViewGeometry, DrawingViewSource, ExtrudeData, ExtrudeMode, FeatureNode, ServerResponse, SketchData, SketchPlaneRef,
    SketchSegment, StudioTabId, StudioTabKind,
};
use inventia_server::ServerEngine;

const PART_TAB: StudioTabId = 1;

fn call(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> ServerResponse {
    let mut t = tab;
    engine.handle_client_request(1, &mut t, req, 1).0
}

fn snap(engine: &mut ServerEngine, tab: StudioTabId, req: ClientRequest) -> DocumentSnapshot {
    match call(engine, tab, req) {
        ServerResponse::Snapshot(s) => *s,
        other => panic!("{other:?}"),
    }
}

fn dim(id: u32, kind: DimensionKind, value_mm: f64, label: [f64; 2], tolerance: &str) -> SketchConstraint {
    SketchConstraint::Dimension {
        id,
        kind,
        value_mm,
        label_pos_uv: DVec2::from_array(label),
        driven: false,
        tolerance: Some(tolerance.into()),
        expression: None,
    }
}

/// 100 x 50 rectangle centred on the origin, width (±0.1) and height (±0.2) dimensioned.
fn plate_sketch(id: u64) -> SketchData {
    let mut sk = SketchData::new(id, "Plate".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(-50.0, -25.0), DVec2::new(50.0, -25.0), DVec2::new(50.0, 25.0), DVec2::new(-50.0, 25.0)];
    sk.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    sk.curves = sk
        .segments
        .iter()
        .enumerate()
        .map(|(i, s)| SketchCurve::Line { id: i as u32 + 1, start_idx: s.start_idx, end_idx: s.end_idx })
        .collect();
    sk.next_curve_id_counter = 5;
    sk.constraints = vec![
        dim(1, DimensionKind::Horizontal { p0: 0, p1: 1 }, 100.0, [0.0, -35.0], "±0.1"),
        dim(2, DimensionKind::Vertical { p0: 1, p1: 2 }, 50.0, [60.0, 0.0], "±0.2"),
    ];
    refresh_sketch_loops(&mut sk);
    sk
}

/// Ø10 hole at (-30, 0), toleranced +0.1/0.
fn hole_sketch(id: u64) -> SketchData {
    let mut sk = SketchData::new(id, "Hole".into(), SketchPlaneRef::Datum(DatumPlane::Top));
    sk.points = vec![DVec2::new(-30.0, 0.0)];
    sk.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 }];
    sk.next_curve_id_counter = 2;
    sk.constraints = vec![dim(3, DimensionKind::Diameter { curve_id: 1 }, 10.0, [-20.0, 10.0], "+0.1/0")];
    refresh_sketch_loops(&mut sk);
    sk
}

fn extrude(id: u64, sketch_id: u64, depth_mm: f64, symmetric: bool, mode: ExtrudeMode) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric,
        mode,
        target_parts: Vec::new(),
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

fn extents(curves: &[DrawingCurve]) -> ([f64; 2], [f64; 2]) {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    let mut add = |p: [f64; 2]| {
        for k in 0..2 {
            lo[k] = lo[k].min(p[k]);
            hi[k] = hi[k].max(p[k]);
        }
    };
    for c in curves {
        match c {
            DrawingCurve::Line { a, b } => {
                add(*a);
                add(*b);
            }
            DrawingCurve::Circle { center, radius } | DrawingCurve::Arc { center, radius, .. } => {
                add([center[0] - radius, center[1] - radius]);
                add([center[0] + radius, center[1] + radius]);
            }
            DrawingCurve::Polyline(pts) => pts.iter().for_each(|p| add(*p)),
        }
    }
    (lo, hi)
}

fn close(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3
}

fn view_of(s: &DocumentSnapshot, id: u64) -> &DrawingViewGeometry {
    s.drawing_views.iter().find(|v| v.view_id == id).expect("evaluated view")
}

#[test]
fn drawing_views_project_parts_show_toleranced_dimensions_and_export() {
    let mut engine = ServerEngine::default();
    let (s1, e1, s2, e2) = (engine.alloc_id(), engine.alloc_id(), engine.alloc_id(), engine.alloc_id());
    for feature in [
        FeatureNode::Sketch(plate_sketch(s1)),
        extrude(e1, s1, 10.0, false, ExtrudeMode::New),
        FeatureNode::Sketch(hole_sketch(s2)),
        extrude(e2, s2, 30.0, true, ExtrudeMode::Remove),
    ] {
        let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let s = snap(&mut engine, PART_TAB, ClientRequest::GetSnapshot);
    assert_eq!(s.parts.len(), 1);
    let part_id = s.parts[0].part_id;

    let s = snap(&mut engine, PART_TAB, ClientRequest::CreateTab { name: "Drawing 1".into(), kind: StudioTabKind::Drawing });
    let dt = s.active_tab_id;
    let source = DrawingViewSource::Part { tab_id: PART_TAB, part_id };
    let mut ids = Vec::new();
    for (direction, pos) in [(DrawingViewDirection::Front, [100.0, 200.0]), (DrawingViewDirection::Top, [100.0, 100.0])] {
        let view = DrawingView { id: 0, name: format!("{direction:?}"), source, direction, scale: 1.0, position_mm: pos };
        let s = snap(&mut engine, dt, ClientRequest::UpsertDrawingView { view });
        ids.push(s.drawing.as_ref().unwrap().views.last().unwrap().id);
    }
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    assert_eq!(s.drawing_views.len(), 2);

    // Front: the 100 x 10 outline (x = world X, y = world Z), the hole hidden.
    let front = view_of(&s, ids[0]);
    assert!(front.error.is_none(), "{:?}", front.error);
    let (lo, hi) = extents(&front.visible);
    assert!(close(lo, [-50.0, 0.0]) && close(hi, [50.0, 10.0]), "front extents {lo:?} {hi:?}");
    let (hlo, hhi) = extents(&front.hidden);
    assert!(close(hlo, [-35.0, 0.0]) && close(hhi, [-25.0, 10.0]), "hidden hole {hlo:?} {hhi:?}");
    // Only the width is measurable in the front view.
    assert_eq!(front.dimensions.len(), 1, "{:?}", front.dimensions);
    let w = &front.dimensions[0];
    assert_eq!((w.kind, w.text.as_str(), w.tolerance.as_deref()), (DrawingDimensionKind::Linear, "100", Some("±0.1")));
    assert!(close(w.a, [-50.0, 0.0]) && close(w.b, [50.0, 0.0]), "{w:?}");

    // Top: width, height and the hole diameter, each with its tolerance.
    let top = view_of(&s, ids[1]);
    let (lo, hi) = extents(&top.visible);
    assert!(close(lo, [-50.0, -25.0]) && close(hi, [50.0, 25.0]), "top extents {lo:?} {hi:?}");
    assert!(top.visible.iter().any(|c| matches!(c, DrawingCurve::Circle { center, radius } if close(*center, [-30.0, 0.0]) && (radius - 5.0).abs() < 1e-3)), "hole circle");
    let mut dims: Vec<(String, Option<String>)> = top.dimensions.iter().map(|d| (d.text.clone(), d.tolerance.clone())).collect();
    dims.sort();
    assert_eq!(
        dims,
        vec![("100".into(), Some("±0.1".into())), ("50".into(), Some("±0.2".into())), ("Ø10".into(), Some("+0.1/0".into()))]
    );

    // Editing the part updates the view after the rebuild.
    let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(e1, s1, 20.0, false, ExtrudeMode::New) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    let (lo, hi) = extents(&view_of(&s, ids[0]).visible);
    assert!(close(lo, [-50.0, 0.0]) && close(hi, [50.0, 20.0]), "front after edit {lo:?} {hi:?}");

    // Sheet export.
    let dir = std::env::temp_dir().join(format!("inventia_drawing_views_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (format, name) in [(DrawingExportFormat::Dxf, "sheet.dxf"), (DrawingExportFormat::Pdf, "sheet.pdf")] {
        let path = dir.join(name).to_string_lossy().to_string();
        match call(&mut engine, dt, ClientRequest::ExportDrawing { path: path.clone(), format }) {
            ServerResponse::StepExported { path: p, bytes_written } => {
                assert_eq!(p, path);
                let bytes = std::fs::read(&path).expect("written");
                assert_eq!(bytes.len(), bytes_written);
                match format {
                    DrawingExportFormat::Dxf => {
                        let text = String::from_utf8(bytes).unwrap();
                        assert!(text.contains("LINE") && text.contains("CIRCLE") && text.contains("HIDDEN"), "dxf content");
                    }
                    DrawingExportFormat::Pdf => assert!(bytes.starts_with(b"%PDF"), "pdf header"),
                }
            }
            other => panic!("{other:?}"),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // Export from a non-drawing tab is refused.
    assert!(matches!(
        call(&mut engine, PART_TAB, ClientRequest::ExportDrawing { path: dir.join("x.dxf").to_string_lossy().to_string(), format: DrawingExportFormat::Dxf }),
        ServerResponse::Error { .. }
    ));
}

/// Exported DXF / PDF sheets carry the view names and the toleranced dimension texts.
#[test]
fn exported_drawing_carries_view_names_and_dimension_text() {
    let mut engine = ServerEngine::default();
    let (s1, e1) = (engine.alloc_id(), engine.alloc_id());
    for feature in [FeatureNode::Sketch(plate_sketch(s1)), extrude(e1, s1, 10.0, false, ExtrudeMode::New)] {
        let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let part_id = snap(&mut engine, PART_TAB, ClientRequest::GetSnapshot).parts[0].part_id;
    let dt = snap(&mut engine, PART_TAB, ClientRequest::CreateTab { name: "Drawing 1".into(), kind: StudioTabKind::Drawing }).active_tab_id;
    let view = DrawingView {
        id: 0,
        name: "Plate Top".into(),
        source: DrawingViewSource::Part { tab_id: PART_TAB, part_id },
        direction: DrawingViewDirection::Top,
        scale: 1.0,
        position_mm: [100.0, 100.0],
    };
    snap(&mut engine, dt, ClientRequest::UpsertDrawingView { view });
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    let w = s.drawing_views[0].dimensions.iter().find(|d| d.text == "100").expect("width dimension");
    let label = format!("{} {}", w.text, w.tolerance.as_deref().unwrap());
    assert_eq!(label, "100 ±0.1");

    let dir = std::env::temp_dir().join(format!("inventia_drawing_text_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (format, name) in [(DrawingExportFormat::Dxf, "t.dxf"), (DrawingExportFormat::Pdf, "t.pdf")] {
        let path = dir.join(name).to_string_lossy().to_string();
        assert!(matches!(call(&mut engine, dt, ClientRequest::ExportDrawing { path: path.clone(), format }), ServerResponse::StepExported { .. }));
        let text = String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned();
        let (name_shown, dim_shown) = match format {
            // DXF writes `±` as the AutoCAD code `%%p`.
            DrawingExportFormat::Dxf => ("Plate Top".to_string(), "100 %%p0.1".to_string()),
            DrawingExportFormat::Pdf => (format!("({}) Tj", inventia_kernel::drawing::pdf_text_literal("Plate Top")), format!("({}) Tj", inventia_kernel::drawing::pdf_text_literal(&label))),
        };
        assert!(text.contains(&name_shown), "{name} shows the view name");
        assert!(text.contains(&dim_shown), "{name} shows the dimension text {label:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Centre marks, centrelines, dimensions and labels are stored on the model's edges: they follow
/// a part edit, are undone one at a time, reach the exports and go with their view.
#[test]
fn annotations_follow_the_model_and_are_undoable_and_exported() {
    let mut engine = ServerEngine::default();
    let (s1, e1, s2, e2) = (engine.alloc_id(), engine.alloc_id(), engine.alloc_id(), engine.alloc_id());
    for feature in [
        FeatureNode::Sketch(plate_sketch(s1)),
        extrude(e1, s1, 10.0, false, ExtrudeMode::New),
        FeatureNode::Sketch(hole_sketch(s2)),
        extrude(e2, s2, 60.0, true, ExtrudeMode::Remove),
    ] {
        let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature });
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
    }
    let part_id = snap(&mut engine, PART_TAB, ClientRequest::GetSnapshot).parts[0].part_id;
    let dt = snap(&mut engine, PART_TAB, ClientRequest::CreateTab { name: "Drawing 1".into(), kind: StudioTabKind::Drawing }).active_tab_id;
    let mut views = Vec::new();
    for (direction, position_mm) in [(DrawingViewDirection::Top, [100.0, 100.0]), (DrawingViewDirection::Front, [100.0, 200.0])] {
        let source = DrawingViewSource::Part { tab_id: PART_TAB, part_id };
        let view = DrawingView { id: 0, name: format!("{direction:?}"), source, direction, scale: 2.0, position_mm };
        views.push(snap(&mut engine, dt, ClientRequest::UpsertDrawingView { view }).drawing.unwrap().views.last().unwrap().id);
    }
    let (top, front) = (views[0], views[1]);
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    let find = |view: u64, kind: MateAnchorKind, pos: [f64; 2]| -> DrawingSnap {
        let g = view_of(&s, view);
        g.snaps.iter().find(|p| p.kind == kind && close(p.pos, pos)).unwrap_or_else(|| panic!("no {kind:?} at {pos:?}: {:?}", g.snaps)).clone()
    };
    let hole = find(top, MateAnchorKind::CircularEdgeCenter, [-30.0, 0.0]);
    assert!(hole.circle.is_some_and(|(r, full)| (r - 5.0).abs() < 1e-3 && full), "{hole:?}");
    let corners = [[-50.0, 0.0], [-50.0, 10.0]].map(|p| find(front, MateAnchorKind::EdgeEndpoint, p));
    let axis = [[-30.0, 0.0], [-30.0, 10.0]].map(|p| find(front, MateAnchorKind::CircularEdgeCenter, p));

    let mut add = |kind| snap(&mut engine, dt, ClientRequest::UpsertDrawingAnnotation { annotation: DrawingAnnotation { id: 0, kind } });
    add(DrawingAnnotationKind::CenterMark { view_id: top, at: hole.anchor() });
    add(DrawingAnnotationKind::Centerline { view_id: front, a: axis[0].anchor(), b: axis[1].anchor() });
    add(DrawingAnnotationKind::LinearDimension {
        view_id: front,
        a: corners[0].anchor(),
        b: corners[1].anchor(),
        measure: DrawingMeasure::Vertical,
        label_pos: [-60.0, 5.0],
    });
    add(DrawingAnnotationKind::RadialDimension { view_id: top, at: hole.anchor(), diameter: true, label_pos: [-15.0, 15.0] });
    let s = add(DrawingAnnotationKind::Label { text: "Drill through".into(), position_mm: [20.0, 30.0], leader: Some((top, hole.anchor())) });
    let texts = |s: &DocumentSnapshot| s.drawing_annotations.iter().map(|a| a.text.as_ref().map(|t| t.1.clone())).collect::<Vec<_>>();
    assert!(s.drawing_annotations.iter().all(|a| a.error.is_none()), "{:?}", s.drawing_annotations);
    assert_eq!(texts(&s), vec![None, None, Some("10".into()), Some("Ø10".into()), Some("Drill through".into())]);
    // The mark is centred on the hole: sheet = position + 2 x view point.
    let [p, q] = s.drawing_annotations[0].center_lines[0];
    assert!(close([(p[0] + q[0]) / 2.0, p[1]], [40.0, 100.0]) && q[0] - p[0] > 20.0, "{p:?} {q:?}");
    assert!(close(s.drawing_annotations[4].text.as_ref().unwrap().0, [60.0, 130.0]), "label beside its point");

    // A second centreline between the same places of the top view makes no sense.
    let bad = DrawingAnnotationKind::Centerline { view_id: top, a: hole.anchor(), b: hole.anchor() };
    let resp = call(&mut engine, dt, ClientRequest::UpsertDrawingAnnotation { annotation: DrawingAnnotation { id: 0, kind: bad } });
    assert!(matches!(resp, ServerResponse::Error { .. }), "{resp:?}");

    // A thicker plate: the dimension and the centreline grow with it.
    let s = snap(&mut engine, PART_TAB, ClientRequest::UpsertFeature { feature: extrude(e1, s1, 25.0, false, ExtrudeMode::New) });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    assert_eq!(texts(&s)[2], Some("25".into()));
    let [p, q] = s.drawing_annotations[1].center_lines[0];
    assert!((p[1] - q[1]).abs() > 50.0, "{p:?} {q:?}");

    // Delete + undo.
    let label = s.drawing.as_ref().unwrap().annotations[4].id;
    assert_eq!(snap(&mut engine, dt, ClientRequest::DeleteDrawingAnnotation { annotation_id: label }).drawing_annotations.len(), 4);
    let s = snap(&mut engine, dt, ClientRequest::Undo);
    assert_eq!(texts(&s)[4], Some("Drill through".into()));

    // An undo step from before the plate grew comes back on the plate as it is now: undo the
    // label, the diameter and the height (three steps), then redo them.
    for _ in 0..3 {
        snap(&mut engine, dt, ClientRequest::Undo);
    }
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    assert_eq!(s.drawing_annotations.len(), 2);
    assert!(s.drawing_annotations.iter().all(|a| a.error.is_none()), "{:?}", s.drawing_annotations);
    for _ in 0..3 {
        snap(&mut engine, dt, ClientRequest::Redo);
    }
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    assert_eq!(texts(&s)[2], Some("25".into()));

    // Exports: both files carry the texts, the centre lines and the frame inside the page.
    let dir = std::env::temp_dir().join(format!("inventia_drawing_annotations_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut export = |name: &str, format| {
        let path = dir.join(name).to_string_lossy().to_string();
        let r = call(&mut engine, dt, ClientRequest::ExportDrawing { path: path.clone(), format });
        assert!(matches!(r, ServerResponse::StepExported { .. }), "{r:?}");
        String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
    };
    let dxf = export("a.dxf", DrawingExportFormat::Dxf);
    assert!(dxf.contains("Drill through") && dxf.contains("0\nLINE\n8\nCENTER\n") && dxf.contains("0\nSOLID\n"));
    let pdf = export("a.pdf", DrawingExportFormat::Pdf);
    assert!(pdf.contains("(Drill through) Tj") && pdf.contains("[8 1.5 1 1.5] 0 d"));
    assert!(pdf.contains("10.0000 10.0000 400.0000 277.0000 re S"), "frame 10 mm inside the A3 page");
    let _ = std::fs::remove_dir_all(&dir);

    // Without the hole its annotations stay where they were and say so.
    let s = snap(&mut engine, PART_TAB, ClientRequest::DeleteFeature { feature_id: e2 });
    assert!(s.last_error.is_none(), "{:?}", s.last_error);
    let s = snap(&mut engine, dt, ClientRequest::GetSnapshot);
    assert!(s.drawing_annotations[0].error.is_some() && !s.drawing_annotations[0].center_lines.is_empty(), "{:?}", s.drawing_annotations[0]);
    assert!(s.drawing_annotations[2].error.is_none());

    // Reopening the document changes neither: the lost ones do not grab another edge.
    let errors = |s: &DocumentSnapshot| s.drawing_annotations.iter().map(|a| a.error.is_some()).collect::<Vec<_>>();
    let mut reopened = ServerEngine::default();
    reopened.load_document_state(&engine.to_document_state());
    let again = snap(&mut reopened, dt, ClientRequest::GetSnapshot);
    assert_eq!((errors(&again), texts(&again)), (errors(&s), texts(&s)));

    // Deleting a view takes its annotations along, in one undo step.
    let s = snap(&mut engine, dt, ClientRequest::DeleteDrawingView { view_id: top });
    assert_eq!(s.drawing.unwrap().annotations.len(), 2);
    let s = snap(&mut engine, dt, ClientRequest::Undo);
    let d = s.drawing.unwrap();
    assert_eq!((d.views.len(), d.annotations.len()), (2, 5));
}
