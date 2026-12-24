//! A rebuild that reuses earlier results gives exactly what a fresh kernel gives, and parts keep
//! their ids when the features before them change.

use inventia_kernel::{CadKernel, OcctKernel, PartIds, PartOverrides};
use inventia_math::{DVec2, DatumPlane};
use inventia_protocol::{ExtrudeData, ExtrudeMode, FeatureId, FeatureNode, PartBody, PartIdEntry, SketchCurve, SketchData, SketchPlaneRef};

fn circles(id: FeatureId, at: &[(f64, f64)]) -> FeatureNode {
    let mut s = SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(DatumPlane::Top));
    for (i, &(x, r)) in at.iter().enumerate() {
        s.points.push(DVec2::new(x, 0.0));
        s.curves.push(SketchCurve::Circle { id: i as u32 + 1, center_idx: i, radius_mm: r });
    }
    s.recompute_loops();
    FeatureNode::Sketch(s)
}

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64, mode: ExtrudeMode, target_parts: Vec<u32>) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
        id,
        name: format!("Extrude {id}"),
        sketch_id,
        selected_regions: Vec::new(),
        selected_faces: Vec::new(),
        depth_mm,
        symmetric: false,
        mode,
        merge_all: target_parts.is_empty(),
        target_parts,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    })
}

fn rebuild(k: &mut OcctKernel, features: &mut [FeatureNode]) -> Vec<PartBody> {
    let out = k.rebuild(features, None, None, &PartOverrides::default()).unwrap();
    assert!(out.feature_errors.is_empty(), "{:?}", out.feature_errors);
    out.parts
}

fn ids(parts: &[PartBody]) -> Vec<u32> {
    parts.iter().map(|p| p.part_id).collect()
}

/// Posts (one part each), a plate next to them and a hole in the plate.
fn model(posts: &[(f64, f64)]) -> Vec<FeatureNode> {
    vec![
        circles(1, posts),
        extrude(2, 1, 10.0, ExtrudeMode::New, vec![]),
        circles(3, &[(200.0, 30.0)]),
        extrude(4, 3, 5.0, ExtrudeMode::New, vec![]),
        circles(5, &[(200.0, 4.0)]),
        extrude(6, 5, 5.0, ExtrudeMode::Remove, vec![3]),
    ]
}

#[test]
fn a_part_keeps_its_id_when_an_earlier_feature_makes_more_or_fewer_parts() {
    let mut k = OcctKernel::default();
    let two = [(0.0, 5.0), (20.0, 5.0)];
    let parts = rebuild(&mut k, &mut model(&two));
    assert_eq!(ids(&parts), [1, 2, 3]);
    let plate = parts[2].mass_props.volume_mm3;

    // A third post: the plate stays part 3 and the cut still finds it.
    let more = rebuild(&mut k, &mut model(&[two[0], two[1], (40.0, 5.0)]));
    assert_eq!(ids(&more), [1, 2, 4, 3]);
    assert!((more[3].mass_props.volume_mm3 - plate).abs() < 1e-6);
    let fewer = rebuild(&mut k, &mut model(&two[..1]));
    assert_eq!(ids(&fewer), [1, 3]);
    assert_eq!(ids(&rebuild(&mut k, &mut model(&two))), [1, 2, 3], "a part that comes back is the same part");

    // The table is all a new kernel needs.
    let saved = k.part_ids.entries();
    let mut reloaded = OcctKernel::default();
    reloaded.part_ids = PartIds::from_entries(&saved);
    assert_eq!(ids(&rebuild(&mut reloaded, &mut model(&[two[0], two[1], (40.0, 5.0)]))), [1, 2, 4, 3]);
}

#[test]
fn two_parts_claiming_one_id_after_a_merge_are_told_apart() {
    let entry = |feature_id, part_id| PartIdEntry { feature_id, index: 0, part_id };
    let mut k = OcctKernel::default();
    k.part_ids = PartIds::from_entries(&[entry(2, 1), entry(4, 1)]);
    let parts = rebuild(&mut k, &mut model(&[(0.0, 5.0)])[..4]);
    assert_eq!(ids(&parts), [1, 2]);
}

#[test]
fn reused_results_equal_a_fresh_rebuild() {
    let mut kept = OcctKernel::default();
    let base = [(0.0, 5.0), (20.0, 5.0)];
    rebuild(&mut kept, &mut model(&base));
    let edits: [&dyn Fn(&mut Vec<FeatureNode>); 4] = [
        &|_| {},
        &|f| f[0] = circles(1, &[(0.0, 7.0), (20.0, 5.0)]),
        &|f| f[4] = circles(5, &[(205.0, 6.0)]),
        &|f| f[3] = extrude(4, 3, 9.0, ExtrudeMode::New, vec![]),
    ];
    for (i, edit) in edits.iter().enumerate() {
        let mut features = model(&base);
        edit(&mut features);
        let a = rebuild(&mut kept, &mut features.clone());
        let b = rebuild(&mut OcctKernel::default(), &mut features);
        assert_eq!(ids(&a), ids(&b), "edit {i}");
        for (a, b) in a.iter().zip(&b) {
            assert!((a.mass_props.volume_mm3 - b.mass_props.volume_mm3).abs() < 1e-9, "edit {i}");
            assert_eq!(a.mesh.content_hash(), b.mesh.content_hash(), "edit {i}: same mesh, face and edge ids");
        }
    }
}
