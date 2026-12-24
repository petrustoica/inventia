//! STEP export goes through an OCCT XCAF document. Each part is one STEP product carrying
//! its name, colour and material (name + density); reading the file back with
//! `STEPCAFControl_Reader` returns them, and the geometry round-trips unchanged.

use std::collections::HashMap;
use std::path::PathBuf;

use inventia_kernel::occt_ffi::{self, OcctShape, StepPart};
use inventia_kernel::{CadKernel, KernelRebuildOutput, OcctKernel, PartOverrides, refresh_sketch_loops};
use inventia_math::{DVec2, DVec3, DatumPlane};
use inventia_protocol::{
    ExtrudeData, ExtrudeMode, FeatureId, FeatureNode, PartId, PartMaterial, SketchData, SketchPlaneRef,
    SketchSegment,
};

fn rect_sketch(id: FeatureId, min: DVec2, max: DVec2) -> SketchData {
    let mut s = SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(DatumPlane::Top));
    s.points = vec![DVec2::new(min.x, min.y), DVec2::new(max.x, min.y), DVec2::new(max.x, max.y), DVec2::new(min.x, max.y)];
    s.segments = (0..4).map(|i| SketchSegment { start_idx: i, end_idx: (i + 1) % 4 }).collect();
    refresh_sketch_loops(&mut s);
    s
}

fn extrude(id: FeatureId, sketch_id: FeatureId, depth_mm: f64) -> FeatureNode {
    FeatureNode::Extrude(ExtrudeData {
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
        mode: ExtrudeMode::New,
        target_parts: Vec::new(),
        merge_all: false,
    })
}

/// Two separate blocks: 20x10x5 (1000 mm^3) and 10x10x10 (1000 mm^3).
fn two_blocks() -> Vec<FeatureNode> {
    vec![
        FeatureNode::Sketch(rect_sketch(1, DVec2::new(0.0, 0.0), DVec2::new(20.0, 10.0))),
        extrude(2, 1, 5.0),
        FeatureNode::Sketch(rect_sketch(3, DVec2::new(50.0, 0.0), DVec2::new(60.0, 10.0))),
        extrude(4, 3, 10.0),
    ]
}

fn temp_step(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("inventia_step_metadata_tests");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{name}_{}.step", std::process::id()))
}

fn rebuild(kernel: &mut OcctKernel, colors: &HashMap<PartId, [f32; 4]>, materials: &HashMap<PartId, PartMaterial>) -> KernelRebuildOutput {
    let vis = HashMap::new();
    kernel.rebuild(&mut two_blocks(), None, None, &PartOverrides::new(&vis, colors, materials)).expect("rebuild")
}

fn assert_color_close(got: [f32; 4], want: [f32; 4]) {
    for (g, w) in got.iter().take(3).zip(want.iter()) {
        assert!((g - w).abs() < 2e-3, "colour {got:?} != {want:?}");
    }
}

#[test]
fn exported_parts_keep_name_colour_and_material() {
    let mut kernel = OcctKernel::default();
    let first = rebuild(&mut kernel, &HashMap::new(), &HashMap::new());
    assert_eq!(first.parts.len(), 2);
    let (a, b) = (first.parts[0].part_id, first.parts[1].part_id);
    let colors = HashMap::from([(a, [0.9f32, 0.1, 0.2, 1.0]), (b, [0.2f32, 0.6, 0.3, 1.0])]);
    let materials = HashMap::from([(a, PartMaterial::steel()), (b, PartMaterial::abs())]);
    let out = rebuild(&mut kernel, &colors, &materials);

    let path = temp_step("kernel_parts");
    let bytes = kernel.export_selected_step_file(path.to_str().unwrap(), &[]).expect("export");
    assert!(bytes > 0);

    let metas = occt_ffi::read_step_part_metadata(&path).expect("read back");
    assert_eq!(metas.len(), 2, "one STEP product per part: {metas:?}");
    for part in &out.parts {
        let meta = metas.iter().find(|m| m.name.as_deref() == Some(part.name.as_str()))
            .unwrap_or_else(|| panic!("part '{}' missing from {metas:?}", part.name));
        assert_color_close(meta.color_rgba.expect("colour written"), part.color_rgba);
        let (mat_name, density) = meta.material.clone().expect("material written");
        let material = part.material.as_ref().expect("material");
        assert_eq!(mat_name, material.name);
        assert!((density - material.density_g_cm3).abs() < 1e-6, "density {density} vs {}", material.density_g_cm3);
    }

    // Geometry unchanged: the file re-imports to the same total volume (2 x 1000 mm^3).
    let shape = OcctShape::import_step(&path).expect("re-import");
    let volume = shape.compute_mass_props().unwrap().volume_mm3;
    assert!((volume - 2000.0).abs() < 1e-3, "volume {volume}");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn selected_part_export_writes_only_that_part() {
    let mut kernel = OcctKernel::default();
    let out = rebuild(&mut kernel, &HashMap::new(), &HashMap::new());
    let part = &out.parts[1];
    let path = temp_step("kernel_selected");
    kernel.export_selected_step_file(path.to_str().unwrap(), &[part.part_id]).expect("export");
    let metas = occt_ffi::read_step_part_metadata(&path).expect("read back");
    assert_eq!(metas.len(), 1, "{metas:?}");
    assert_eq!(metas[0].name.as_deref(), Some(part.name.as_str()));
    assert_eq!(metas[0].material, None, "a part without a material exports none");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn whole_document_export_keeps_metadata() {
    let mut kernel = OcctKernel::default();
    let out = rebuild(&mut kernel, &HashMap::new(), &HashMap::new());
    let path = temp_step("kernel_all");
    kernel.export_step(&path).expect("export");
    let metas = occt_ffi::read_step_part_metadata(&path).expect("read back");
    let mut names: Vec<_> = metas.iter().filter_map(|m| m.name.clone()).collect();
    let mut want: Vec<_> = out.parts.iter().map(|p| p.name.clone()).collect();
    names.sort();
    want.sort();
    assert_eq!(names, want);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn ffi_export_round_trips_utf8_names_and_custom_material() {
    let mut kernel = OcctKernel::default();
    let out = rebuild(&mut kernel, &HashMap::new(), &HashMap::new());
    let path = temp_step("ffi_parts");
    // Reuse the rebuilt shapes through a fresh export of the first part with explicit metadata.
    let shape = {
        let p = temp_step("ffi_src");
        kernel.export_selected_step_file(p.to_str().unwrap(), &[out.parts[0].part_id]).unwrap();
        let s = OcctShape::import_step(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        s
    };
    let moved = shape.translate(DVec3::new(0.0, 100.0, 0.0)).unwrap();
    let parts = [
        StepPart { shape: &shape, name: Some("Halter Ø20 Größe"), color_rgba: Some([0.25, 0.5, 0.75, 1.0]), material: Some(("Custom Steel", 7.1)) },
        StepPart { shape: &moved, name: None, color_rgba: None, material: None },
    ];
    occt_ffi::export_parts_to_step(&parts, &path).expect("export");
    let metas = occt_ffi::read_step_part_metadata(&path).expect("read back");
    assert_eq!(metas.len(), 2, "{metas:?}");
    let named = metas.iter().find(|m| m.material.is_some()).expect("material part");
    assert_eq!(named.name.as_deref(), Some("Halter Ø20 Größe"));
    assert_color_close(named.color_rgba.unwrap(), [0.25, 0.5, 0.75, 1.0]);
    let (mat, density) = named.material.clone().unwrap();
    assert_eq!(mat, "Custom Steel");
    assert!((density - 7.1).abs() < 1e-6, "density {density}");
    let plain = metas.iter().find(|m| m.material.is_none()).expect("plain part");
    assert!(plain.color_rgba.is_none(), "{plain:?}");
    let _ = std::fs::remove_file(&path);
}
