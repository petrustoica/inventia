//! Dragging parts of a mechanism: the mates hold in every frame, the part follows the cursor as
//! far as it can and stops there.

use glam::{DQuat, DVec3, EulerRot};
use inventia_math::assembly_solver::{
    AssemblyMateKind, AssemblyMateSpec, AssemblySolveInstance, DragPull, MateFrame, drag_assembly, quat_to_euler_deg_near, unsatisfied_mates,
};

const BASE: u64 = 1;
const FLAP: u64 = 2;
const SKIN: u64 = 3;
const HORN: u64 = 4;
const ROD: u64 = 5;

fn at(o: [f64; 3]) -> MateFrame {
    MateFrame::new(o, [0.0, 0.0, 1.0], [1.0, 0.0, 0.0])
}

fn mate(id: u64, kind: AssemblyMateKind, a: (u64, [f64; 3]), b: (u64, [f64; 3])) -> AssemblyMateSpec {
    AssemblyMateSpec { id, name: format!("M{id}"), kind, instance_a: a.0, connector_a: at(a.1), instance_b: b.0, connector_b: at(b.1), ..Default::default() }
}

/// A control surface as in an aircraft: a flap on a hinge with its skin fastened to it, moved by
/// a servo horn through a rod.
fn flap() -> (Vec<AssemblySolveInstance>, Vec<AssemblyMateSpec>) {
    use AssemblyMateKind::*;
    let mut base = AssemblySolveInstance::new(BASE, [0.0; 3], [0.0; 3]);
    base.grounded = true;
    let parts = vec![
        base,
        AssemblySolveInstance::new(FLAP, [100.0, 0.0, 0.0], [0.0; 3]),
        AssemblySolveInstance::new(SKIN, [100.0, 0.0, 0.0], [0.0; 3]),
        AssemblySolveInstance::new(HORN, [0.0, 0.0, 0.0], [0.0; 3]),
        AssemblySolveInstance::new(ROD, [0.0, 20.0, 0.0], [0.0; 3]),
    ];
    let mates = vec![
        mate(1, Revolute, (BASE, [100.0, 0.0, 0.0]), (FLAP, [0.0; 3])),
        mate(2, Fastened, (FLAP, [0.0; 3]), (SKIN, [0.0; 3])),
        mate(3, Revolute, (BASE, [0.0; 3]), (HORN, [0.0; 3])),
        mate(4, Revolute, (HORN, [0.0, 20.0, 0.0]), (ROD, [0.0; 3])),
        mate(5, Cylindrical, (FLAP, [0.0, 25.0, 0.0]), (ROD, [100.0, 5.0, 0.0])),
    ];
    (parts, mates)
}

fn world(p: &AssemblySolveInstance, local: DVec3) -> DVec3 {
    let r = p.rotation_deg;
    DVec3::from_array(p.translation_mm) + DQuat::from_euler(EulerRot::XYZ, r[0].to_radians(), r[1].to_radians(), r[2].to_radians()) * local
}

fn pull(p: &AssemblySolveInstance, grab: DVec3, to: DVec3) -> DragPull {
    DragPull { id: p.id, grab_local_mm: grab.to_array(), to_mm: to.to_array(), rotation_deg: p.rotation_deg, turning: false, along: [0.0; 3] }
}

/// One frame per target, as while the mouse moves. No part may jump.
fn drag(parts: &mut [AssemblySolveInstance], mates: &[AssemblyMateSpec], grabbed: usize, grab: DVec3, targets: impl Iterator<Item = DVec3>, most: f64) {
    let start = parts[grabbed].clone();
    for (n, to) in targets.enumerate() {
        let before = parts.to_vec();
        for _ in 0..8 {
            if !drag_assembly(parts, &[], mates, &[DragPull { id: start.id, ..pull(&start, grab, to) }]) {
                break;
            }
        }
        assert_eq!(unsatisfied_mates(parts, mates), Vec::<u64>::new(), "frame {n}");
        for (a, b) in before.iter().zip(parts.iter()) {
            let way = (world(a, DVec3::new(10.0, 10.0, 0.0)) - world(b, DVec3::new(10.0, 10.0, 0.0))).length();
            assert!(way < most, "frame {n}: part {} jumped {way} mm", a.id);
        }
    }
}

#[test]
fn a_part_fastened_to_a_hinged_one_turns_with_it_after_the_cursor() {
    let (mut parts, mates) = flap();
    let grab = DVec3::new(150.0, 0.0, 0.0);
    // Round the hinge, but the cursor is not on the circle.
    let path = (0..60).map(|k| {
        let a = f64::from(k) * 0.5_f64.to_radians();
        DVec3::new(100.0 + 190.0 * a.cos(), 190.0 * a.sin(), 40.0)
    });
    drag(&mut parts, &mates, 2, grab, path, 8.0);
    let tip = world(&parts[2], grab) - DVec3::new(100.0, 0.0, 0.0);
    assert!((tip.y.atan2(tip.x).to_degrees() - 29.5).abs() < 0.05, "{tip}");
    assert!((tip.length() - 150.0).abs() < 0.02);
    // The servo went along.
    assert!(parts[3].rotation_deg[2] > 20.0, "{:?}", parts[3]);
    // And back: everything is where it was.
    let (first, _) = flap();
    let to = world(&first[2], grab);
    while drag_assembly(&mut parts, &[], &mates, &[pull(&first[2], grab, to)]) {}
    for (a, b) in first.iter().zip(&parts) {
        assert!((world(a, DVec3::X * 50.0) - world(b, DVec3::X * 50.0)).length() < 0.05, "{a:?} {b:?}");
    }
}

#[test]
fn far_beyond_its_reach_a_mechanism_stops_and_comes_back() {
    let (mut parts, mates) = flap();
    let grab = DVec3::new(150.0, 0.0, 0.0);
    // The linkage cannot go all the way round; the cursor goes far off and returns.
    let path = |k: i32| DVec3::new(250.0 - f64::from(k) * 9.0, f64::from(k) * 9.0, 0.0);
    drag(&mut parts, &mates, 2, grab, (0..80).chain((0..80).rev()).map(path), 90.0);
    let end = world(&parts[2], grab);
    assert!((end - DVec3::new(250.0, 0.0, 0.0)).length() < 0.5, "{end}");
}

#[test]
fn a_cursor_that_leaps_does_not_tear_the_parts_apart() {
    let (mut parts, mates) = flap();
    let start = parts[2].clone();
    for to in [DVec3::new(900.0, 900.0, 500.0), DVec3::new(-800.0, 300.0, 0.0), DVec3::new(100.0, 0.0, 0.0), DVec3::new(240.0, -30.0, 0.0)] {
        drag_assembly(&mut parts, &[], &mates, &[pull(&start, DVec3::new(150.0, 0.0, 0.0), to)]);
        assert_eq!(unsatisfied_mates(&parts, &mates), Vec::<u64>::new());
    }
}

#[test]
fn a_part_fastened_to_the_ground_stays() {
    let (mut parts, mut mates) = flap();
    mates.push(mate(9, AssemblyMateKind::Fastened, (BASE, [100.0, 0.0, 0.0]), (FLAP, [0.0; 3])));
    let before = parts.clone();
    assert!(!drag_assembly(&mut parts, &[], &mates, &[pull(&before[2], DVec3::X, DVec3::new(500.0, 80.0, 9.0))]));
    for (a, b) in before.iter().zip(&parts) {
        assert!((world(a, DVec3::X * 100.0) - world(b, DVec3::X * 100.0)).length() < 1e-3);
    }
}

#[test]
fn on_a_plane_a_part_slides_and_does_not_spin() {
    let mut base = AssemblySolveInstance::new(BASE, [0.0; 3], [0.0; 3]);
    base.grounded = true;
    let mut parts = vec![base, AssemblySolveInstance::new(FLAP, [0.0; 3], [0.0; 3])];
    let mates = [mate(1, AssemblyMateKind::Planar, (BASE, [0.0; 3]), (FLAP, [0.0; 3]))];
    // Seen from above: the height of the cursor counts little.
    let p = DragPull { along: [0.0, 0.0, 1.0], ..pull(&parts[1], DVec3::new(80.0, 0.0, 0.0), DVec3::new(130.0, 60.0, 0.0)) };
    while drag_assembly(&mut parts, &[], &mates, std::slice::from_ref(&p)) {}
    let (t, r) = (parts[1].translation_mm, parts[1].rotation_deg);
    assert!((t[0] - 50.0).abs() < 1e-3 && (t[1] - 60.0).abs() < 1e-3 && t[2].abs() < 1e-3, "{t:?}");
    assert!(r.iter().all(|a| a.abs() < 0.01), "{r:?}");
}

#[test]
fn turning_a_hinged_part_turns_it_about_its_hinge() {
    let (mut parts, mates) = flap();
    let p = DragPull { rotation_deg: [0.0, 0.0, 20.0], turning: true, ..pull(&parts[2], DVec3::new(70.0, 0.0, 0.0), DVec3::new(170.0, 0.0, 0.0)) };
    while drag_assembly(&mut parts, &[], &mates, std::slice::from_ref(&p)) {}
    assert!((parts[2].rotation_deg[2] - 20.0).abs() < 0.2, "{:?}", parts[2]);
    assert_eq!(unsatisfied_mates(&parts, &mates), Vec::<u64>::new());
}

#[test]
fn a_part_without_mates_goes_with_the_cursor_and_a_subassembly_as_one() {
    let mut parts = vec![AssemblySolveInstance::new(7, [0.0; 3], [0.0, 0.0, 90.0]), AssemblySolveInstance::new(8, [0.0, 40.0, 0.0], [0.0; 3])];
    let p = pull(&parts[1], DVec3::ZERO, DVec3::new(5.0, 45.0, 6.0));
    assert!(!drag_assembly(&mut parts, &[vec![0, 1]], &[], &[p]));
    for (p, t) in parts.iter().zip([[5.0, 5.0, 6.0], [5.0, 45.0, 6.0]]) {
        assert!((DVec3::from_array(p.translation_mm) - DVec3::from_array(t)).length() < 1e-9, "{p:?}");
    }
}

#[test]
fn a_subassembly_on_a_hinge_turns_as_one() {
    use AssemblyMateKind::Revolute;
    let (parts, _) = flap();
    let mut parts = parts[..3].to_vec();
    parts[2].translation_mm = [150.0, 0.0, 0.0];
    // Only one of the two members is mated; the other one is grabbed.
    let mates = [mate(1, Revolute, (BASE, [100.0, 0.0, 0.0]), (FLAP, [0.0; 3]))];
    let p = pull(&parts[2], DVec3::ZERO, DVec3::new(100.0, 90.0, 0.0));
    while drag_assembly(&mut parts, &[vec![2, 1]], &mates, std::slice::from_ref(&p)) {}
    assert_eq!(unsatisfied_mates(&parts, &mates), Vec::<u64>::new());
    assert!((world(&parts[2], DVec3::ZERO) - DVec3::new(100.0, 50.0, 0.0)).length() < 0.05, "{:?}", parts[2]);
}

#[test]
fn loose_parts_on_a_hinge_of_their_own_go_along() {
    let (parts, _) = flap();
    let mut parts = parts[1..3].to_vec();
    let mates = [mate(1, AssemblyMateKind::Revolute, (FLAP, [0.0; 3]), (SKIN, [0.0; 3]))];
    let p = pull(&parts[1], DVec3::new(50.0, 0.0, 0.0), DVec3::new(350.0, 80.0, 30.0));
    while drag_assembly(&mut parts, &[], &mates, std::slice::from_ref(&p)) {}
    assert!((DVec3::from_array(parts[1].translation_mm) - DVec3::new(300.0, 80.0, 30.0)).length() < 1e-3, "{parts:?}");
    assert_eq!(unsatisfied_mates(&parts, &mates), Vec::<u64>::new());
}

#[test]
fn a_rotation_near_ninety_degrees_about_y_is_kept_exactly() {
    let quat = |r: [f64; 3]| DQuat::from_euler(EulerRot::XYZ, r[0].to_radians(), r[1].to_radians(), r[2].to_radians());
    for y in [90.0, 89.9999999, 89.9999, 89.99, 89.0, -90.0, -89.99999, 91.0, 12.0] {
        for (x, z) in [(0.0, 0.0), (33.0, -71.0), (-160.0, 100.0)] {
            let q = quat([x, y, z]);
            let back = quat(quat_to_euler_deg_near(q, [10.0, 80.0, 20.0]));
            assert!((q * DVec3::ONE - back * DVec3::ONE).length() < 1e-9 && (q * DVec3::X - back * DVec3::X).length() < 1e-9, "{x} {y} {z}");
        }
    }
}
