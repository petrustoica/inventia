//! "Merge with all bodies" includes hidden bodies, and the merged body is visible.

use std::collections::HashMap;

use inventia_kernel::{CadKernel, OcctKernel, PartOverrides, refresh_sketch_loops};
use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::{
    ExtrudeData, ExtrudeMode, FeatureId, FeatureNode, PartId, RevolveAxis, RevolveData, SketchData,
    SketchPlaneRef, SketchSegment,
};

fn rect_sketch(id: FeatureId, plane: DatumPlane, min: DVec2, max: DVec2) -> SketchData {
    let mut s = SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(plane));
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
    refresh_sketch_loops(&mut s);
    s
}

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode) -> ExtrudeData {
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
        target_parts: Vec::new(),
        merge_all: true,
    }
}

fn rebuild_hiding(features: &mut [FeatureNode], hidden: &[PartId]) -> inventia_kernel::KernelRebuildOutput {
    let visibility: HashMap<PartId, bool> = hidden.iter().map(|&p| (p, false)).collect();
    let colors = HashMap::new();
    let densities = HashMap::new();
    OcctKernel::default()
        .rebuild(features, None, None, &PartOverrides::new(&visibility, &colors, &densities))
        .expect("rebuild")
}

/// Two side-by-side 20x20x10 blocks (parts 1 and 2) and a 10x10x15 tool straddling both.
fn two_blocks_and_tool() -> Vec<FeatureNode> {
    vec![
        FeatureNode::Sketch(rect_sketch(1, DatumPlane::Top, DVec2::new(-20.0, -10.0), DVec2::new(0.0, 10.0))),
        FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New)),
        FeatureNode::Sketch(rect_sketch(3, DatumPlane::Top, DVec2::new(0.0, -10.0), DVec2::new(20.0, 10.0))),
        FeatureNode::Extrude(extrude(4, 3, 10.0, ExtrudeMode::New)),
        FeatureNode::Sketch(rect_sketch(5, DatumPlane::Top, DVec2::new(-5.0, -5.0), DVec2::new(5.0, 5.0))),
        FeatureNode::Extrude(extrude(6, 5, 15.0, ExtrudeMode::Add)),
    ]
}

const MERGED_VOLUME: f64 = 40.0 * 20.0 * 10.0 + 10.0 * 10.0 * 5.0;

#[test]
fn merge_all_extrude_merges_hidden_body_into_visible_one() {
    for hidden in [vec![1], vec![2]] {
        let mut features = two_blocks_and_tool();
        let out = rebuild_hiding(&mut features, &hidden);
        assert_eq!(out.parts.len(), 1, "hidden part {hidden:?} must be merged too");
        let p = &out.parts[0];
        assert!(p.visible, "merged body must be visible (hidden {hidden:?})");
        assert!(!hidden.contains(&p.part_id), "merged body keeps the visible body's id");
        assert!((p.mass_props.volume_mm3 - MERGED_VOLUME).abs() < 1.0, "volume {}", p.mass_props.volume_mm3);
    }
}

#[test]
fn merge_all_extrude_into_only_hidden_bodies_gives_visible_body() {
    let mut features = two_blocks_and_tool();
    let out = rebuild_hiding(&mut features, &[1, 2]);
    assert_eq!(out.parts.len(), 1, "both hidden parts must be merged");
    let p = &out.parts[0];
    assert!(p.visible, "merged body of hidden bodies must be visible");
    assert!((p.mass_props.volume_mm3 - MERGED_VOLUME).abs() < 1.0);
    assert_eq!(p.name, "Part 1", "merged body keeps the first hidden body's name");

    // Deterministic, and the new id can itself be hidden again.
    let again = rebuild_hiding(&mut two_blocks_and_tool(), &[1, 2]);
    assert_eq!(again.parts[0].part_id, p.part_id);
    let rehidden = rebuild_hiding(&mut two_blocks_and_tool(), &[1, 2, p.part_id]);
    assert!(!rehidden.parts[0].visible, "the merged body can be hidden by its own id");
}

#[test]
fn merge_all_revolve_merges_with_hidden_body() {
    let mut features = vec![
        FeatureNode::Sketch(rect_sketch(1, DatumPlane::Top, DVec2::new(-20.0, -20.0), DVec2::new(20.0, 20.0))),
        FeatureNode::Extrude(extrude(2, 1, 10.0, ExtrudeMode::New)),
        FeatureNode::Sketch(rect_sketch(3, DatumPlane::Front, DVec2::new(5.0, 0.0), DVec2::new(15.0, 20.0))),
        FeatureNode::Revolve(RevolveData {
            id: 4,
            name: "Revolve 4".into(),
            sketch_id: 3,
            selected_regions: Vec::new(),
            axis: RevolveAxis::WorldZ,
            angle_deg: 360.0,
            symmetric: false,
            mode: ExtrudeMode::Add,
            target_parts: Vec::new(),
            merge_all: true,
        }),
    ];
    let out = rebuild_hiding(&mut features, &[1]);
    assert_eq!(out.parts.len(), 1, "revolve must merge with the hidden block");
    assert!(out.parts[0].visible);
    let ring_above = std::f64::consts::PI * (15.0f64.powi(2) - 5.0f64.powi(2)) * 10.0;
    let expected = 40.0 * 40.0 * 10.0 + ring_above;
    assert!((out.parts[0].mass_props.volume_mm3 - expected).abs() < 5.0, "volume {}", out.parts[0].mass_props.volume_mm3);
}
