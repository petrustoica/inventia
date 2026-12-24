//! `MateReferenceDef` local offsets (translation, rotation, primary-axis flip) applied on
//! top of the base frame by `resolved_frame`.

use inventia_math::{DVec3, MateFrame};
use inventia_protocol::MateReferenceDef;

fn close(a: [f64; 3], b: [f64; 3]) -> bool {
    (DVec3::from_array(a) - DVec3::from_array(b)).length() < 1e-9
}

fn base() -> MateReferenceDef {
    // Base frame on a face whose normal is +Y, x along +X (so the frame's y is -Z).
    MateReferenceDef::new(1, "MC".into(), 3, MateFrame::new([1.0, 2.0, 3.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]))
}

#[test]
fn new_connector_is_visible_without_offsets_and_resolves_to_its_base_frame() {
    let mc = base();
    assert!(mc.visible);
    assert!(!mc.has_local_offsets());
    assert_eq!(mc.resolved_frame(), mc.frame);
}

#[test]
fn translation_is_along_the_base_frame_axes() {
    let mut mc = base();
    mc.offset_mm = [10.0, 0.0, 5.0];
    let f = mc.resolved_frame();
    // x = +X, z = +Y: 10 along X, 5 along Y.
    assert!(close(f.origin_local_mm, [11.0, 7.0, 3.0]), "{:?}", f.origin_local_mm);
    assert!(close(f.z_axis_local, [0.0, 1.0, 0.0]));
    assert!(close(f.x_axis_local, [1.0, 0.0, 0.0]));
    // The base frame itself is unchanged.
    assert_eq!(mc.frame.origin_local_mm, [1.0, 2.0, 3.0]);
}

#[test]
fn rotation_is_about_the_frame_axes_in_degrees() {
    let mut mc = base();
    mc.rotation_deg = [0.0, 0.0, 90.0];
    let f = mc.resolved_frame();
    // 90 deg about the frame z (+Y): x goes to the frame's y axis = z cross x = +Y cross +X = -Z.
    assert!(close(f.x_axis_local, [0.0, 0.0, -1.0]), "{:?}", f.x_axis_local);
    assert!(close(f.z_axis_local, [0.0, 1.0, 0.0]));
    assert!(close(f.origin_local_mm, [1.0, 2.0, 3.0]));
}

#[test]
fn flip_reverses_the_primary_axis_and_keeps_x() {
    let mut mc = base();
    mc.flip_z = true;
    let f = mc.resolved_frame();
    assert!(close(f.z_axis_local, [0.0, -1.0, 0.0]), "{:?}", f.z_axis_local);
    assert!(close(f.x_axis_local, [1.0, 0.0, 0.0]));

    // Flip is applied before the rotation: rotating 90 deg about the flipped z turns x the
    // other way.
    mc.rotation_deg = [0.0, 0.0, 90.0];
    let f = mc.resolved_frame();
    assert!(close(f.x_axis_local, [0.0, 0.0, 1.0]), "{:?}", f.x_axis_local);
}

#[test]
fn offsets_round_trip_through_the_wire_and_json() {
    let mut mc = base();
    mc.visible = false;
    mc.offset_mm = [1.5, -2.0, 3.25];
    mc.rotation_deg = [10.0, 20.0, 30.0];
    mc.flip_z = true;
    let json = serde_json::to_string(&mc).unwrap();
    let back: MateReferenceDef = serde_json::from_str(&json).unwrap();
    assert_eq!(back, mc);
    let bytes = bincode::serialize(&mc).unwrap();
    let back: MateReferenceDef = bincode::deserialize(&bytes).unwrap();
    assert_eq!(back, mc);
}
