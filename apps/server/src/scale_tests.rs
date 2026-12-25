//! [scale] STEP import placement (kernel -> engine -> TCP snapshot), the end-to-end scale
//! benchmark and the two-client soak. The heavy ones are `#[ignore]`d:
//! `cargo test --release -p inventia-server -- --ignored --nocapture scale_`.

use std::time::Duration;

use inventia_math::DVec3;
use inventia_protocol::{ClientRequest, ServerResponse};

use crate::bench::{BenchClient, start_temp_node, temp_dir};
use crate::scale_fixture;

fn bounds_of(s: &inventia_protocol::DocumentSnapshot) -> Vec<(DVec3, DVec3)> {
    s.parts.iter().filter_map(|p| p.mesh.bounds.map(|b| (b.min.as_dvec3(), b.max.as_dvec3()))).collect()
}

/// Shifted-parts report: every imported part must sit where its source solid was, at the B-rep
/// level (mass-props centroid), the mesh level (engine) and the wire level (TCP snapshot).
#[test]
fn step_import_parts_land_at_source_positions() {
    let n = 150;
    let dir = temp_dir("placement");
    let step = dir.join("placement.step");
    let expected = scale_fixture::write_step(&step, n).expect("write STEP");

    // Engine level (kernel + ServerEngine, no network).
    let mut e = crate::ServerEngine::default();
    let resp = e.handle_request(ClientRequest::ImportStep { path: step.to_string_lossy().into_owned() });
    let ServerResponse::Snapshot(snap) = resp else { panic!("snapshot expected") };
    assert_eq!(snap.parts.len(), n, "one part per solid");
    for (pi, p) in snap.parts.iter().enumerate() {
        let com = DVec3::from_array(p.mass_props.center_of_mass_mm);
        let best = expected.iter().map(|x| (x.center() - com).length()).fold(f64::INFINITY, f64::min);
        assert!(best < 1e-3, "B-rep centroid of part #{pi} is {best} mm away from every source solid");
    }
    let errs = scale_fixture::placement_errors(&bounds_of(&snap), &expected);
    let worst = errs.iter().map(|x| x.center_err_mm).fold(0.0, f64::max);
    assert!(worst < 0.05, "engine mesh bounds shifted: {:?}", errs.iter().max_by(|a, b| a.center_err_mm.total_cmp(&b.center_err_mm)));
    let mut sources: Vec<usize> = errs.iter().map(|x| x.source_index).collect();
    sources.sort_unstable();
    sources.dedup();
    assert_eq!(sources.len(), n, "every source solid matched exactly once");
    // Faces / edges carry the part id of their own part (stamping), never a neighbour's.
    for p in &snap.parts {
        let base = p.part_id * 10_000;
        assert!(p.mesh.faces.iter().all(|f| f.face_id / 10_000 == p.part_id), "face ids of part {}", p.part_id);
        assert!(p.mesh.vertex_face_ids.iter().all(|&f| f == 0 || f / 10_000 == p.part_id));
        assert!(p.mesh.edges.iter().all(|ed| ed.part_id == p.part_id && ed.edge_id > base));
        assert!(p.mesh.indices.iter().all(|&i| (i as usize) < p.mesh.positions_mm.len()), "indices are part-local");
    }

    // Wire level (real node, TCP, vault-backed session).
    let node = start_temp_node(&dir);
    let mut c = BenchClient::connect(node.local_addr);
    c.open_new_document("STEP import");
    let rep = c.call(ClientRequest::ImportStep { path: step.to_string_lossy().into_owned() });
    let wire = rep.snapshot().expect("snapshot over TCP");
    assert!(wire.parts.iter().all(|p| !p.mesh.is_stub()), "first transfer carries full meshes");
    let errs = scale_fixture::placement_errors(&bounds_of(wire), &expected);
    let worst = errs.iter().map(|x| x.center_err_mm).fold(0.0, f64::max);
    assert!(worst < 0.05, "snapshot mesh bounds shifted over the wire: {worst} mm");
    // Vertex data (not only bounds) agrees with the bounds.
    for p in &wire.parts {
        let b = p.mesh.bounds.expect("bounds");
        for v in &p.mesh.positions_mm {
            for (k, c) in v.iter().enumerate() {
                assert!(*c >= b.min[k] - 1e-3 && *c <= b.max[k] + 1e-3);
            }
        }
    }
    drop(c);
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Assembly-structured STEP (nested locations, shared geometry): every occurrence lands at its
/// composed world transform (B-rep centroid and mesh AABB center).
#[test]
fn step_assembly_nested_transforms_are_applied() {
    let dir = temp_dir("asmstep");
    let step = dir.join("assembly.step");
    let centers = scale_fixture::write_step_assembly(&step, 8, 6).expect("write assembly STEP");
    let mut e = crate::ServerEngine::default();
    let ServerResponse::Snapshot(snap) = e.handle_request(ClientRequest::ImportStep { path: step.to_string_lossy().into_owned() }) else {
        panic!("snapshot expected")
    };
    assert_eq!(snap.parts.len(), centers.len(), "one part per occurrence");
    let mut matched = vec![false; centers.len()];
    for (pi, p) in snap.parts.iter().enumerate() {
        let com = DVec3::from_array(p.mass_props.center_of_mass_mm);
        let b = p.mesh.bounds.expect("bounds");
        let mesh_c = (b.min.as_dvec3() + b.max.as_dvec3()) * 0.5;
        let (k, d) = centers.iter().enumerate().map(|(k, c)| (k, (*c - com).length())).min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        assert!(d < 1e-3, "occurrence part #{pi}: B-rep centroid {com:?} is {d} mm from the nearest expected center");
        let dm = (mesh_c - centers[k]).length();
        assert!(dm < 0.1, "occurrence part #{pi}: mesh center {mesh_c:?} vs expected {:?} ({dm} mm)", centers[k]);
        matched[k] = true;
    }
    assert!(matched.iter().all(|m| *m), "every occurrence imported once");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn scale_benchmark() {
    let n: usize = std::env::var("INVENTIA_BENCH_SOLIDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let r = crate::bench::run(n, 240, 100);
    r.print();
    assert_eq!(r.parts, n);
    assert!(r.max_center_err_mm < 0.05, "parts shifted");
}

/// Two clients, 500 random small mutations, a mid-run reconnect: no internal errors, both
/// clients converge to the same document, memory stays bounded.
#[test]
#[ignore]
fn scale_soak_two_clients() {
    use inventia_protocol::AssemblyInstance;
    let dir = temp_dir("soak");
    let node = start_temp_node(&dir);
    let mut a = BenchClient::connect(node.local_addr);
    let mut b = BenchClient::connect(node.local_addr);
    let doc = a.open_new_document("Soak");
    b.open_document(&doc);
    let mut ids = inventia_vault::IdAllocator::new_random();
    for f in crate::demo_bracket_features(&mut ids) {
        a.call(ClientRequest::UpsertFeature { feature: f });
    }
    let snap = a.call(ClientRequest::GetSnapshot).snapshot().cloned().unwrap();
    let part = snap.parts[0].part_id;
    let assy = snap.tabs.iter().find(|t| t.kind.is_assembly()).unwrap().id;
    let ws0 = crate::bench::working_set_bytes().unwrap_or(0);

    // Deterministic pseudo-random sequence.
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut internal_errors = 0;
    for step in 0..500 {
        if step == 250 {
            // Mid-run reconnect of B (new connection, empty mesh ledger).
            drop(b);
            b = BenchClient::connect(node.local_addr);
            b.call(ClientRequest::GetSnapshot);
        }
        let c = if rnd() % 2 == 0 { &mut a } else { &mut b };
        let req = match rnd() % 6 {
            0 => ClientRequest::RenamePart { part_id: part, name: format!("P{}", rnd() % 1000) },
            1 => ClientRequest::SetPartColor { part_ids: vec![part], color_rgba: [(rnd() % 100) as f32 / 100.0, 0.5, 0.5, 1.0] },
            2 => ClientRequest::SetPartVisibility { part_ids: vec![part], visible: rnd() % 2 == 0 },
            3 => ClientRequest::SelectTab { tab_id: if rnd() % 2 == 0 { assy } else { snap.active_tab_id } },
            4 => {
                c.call(ClientRequest::SelectTab { tab_id: assy });
                ClientRequest::UpsertAssemblyInstance {
                    instance: AssemblyInstance {
                        instance_id: 0,
                        name: "Bracket".into(),
                        source_tab_id: snap.active_tab_id,
                        source_part_id: part,
                        translation_mm: [(rnd() % 500) as f64, 0.0, 0.0],
                        rotation_deg: [0.0; 3],
                        visible: true,
                        external_doc_path: None,
                        config_overrides: Vec::new(),
                        grounded: false,
                        source_version_tag: None,
                        sub: None,
                    },
                }
            }
            _ => ClientRequest::UpsertVariables {
                variables: vec![inventia_math::StudioVariable {
                    name: "w".into(),
                    expression: format!("{}", 10 + rnd() % 50),
                    value_mm: 0.0,
                    is_angle: false,
                    configurable: false,
                }],
            },
        };
        let rep = c.call(req);
        if let Some(e) = rep.error()
            && e.contains("Internal server error")
        {
            internal_errors += 1;
        }
    }
    assert_eq!(internal_errors, 0, "panics isolated by the node");
    // Converged: both clients see the same persisted document.
    std::thread::sleep(Duration::from_millis(200));
    let sa = a.call(ClientRequest::SelectTab { tab_id: assy }).snapshot().cloned().unwrap();
    let sb = b.call(ClientRequest::SelectTab { tab_id: assy }).snapshot().cloned().unwrap();
    assert_eq!(sa.assembly_instances, sb.assembly_instances);
    assert_eq!(sa.epoch, sb.epoch);
    let pa = a.call(ClientRequest::SelectTab { tab_id: snap.active_tab_id }).snapshot().cloned().unwrap();
    let pb = b.call(ClientRequest::SelectTab { tab_id: snap.active_tab_id }).snapshot().cloned().unwrap();
    assert_eq!(pa.features, pb.features);
    assert_eq!(pa.variables, pb.variables);
    let names = |s: &inventia_protocol::DocumentSnapshot| s.parts.iter().map(|p| (p.part_id, p.name.clone(), p.color_rgba, p.visible)).collect::<Vec<_>>();
    assert_eq!(names(&pa), names(&pb));
    let ws1 = crate::bench::working_set_bytes().unwrap_or(0);
    println!("soak: working set {:.0} MB -> {:.0} MB; bytes in a={} b={}", ws0 as f64 / 1e6, ws1 as f64 / 1e6, a.bytes_in, b.bytes_in);
    assert!(ws1 < ws0 + (512 << 20), "memory grew by more than 512 MB during the soak");
    drop(a);
    drop(b);
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Kernel-only breakdown of a large STEP import (read / explode / tessellate / mass props).
#[test]
#[ignore]
fn scale_step_kernel_breakdown() {
    use inventia_kernel::occt_ffi::OcctShape;
    use std::time::Instant;
    let n: usize = std::env::var("INVENTIA_BENCH_SOLIDS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
    let dir = temp_dir("kbreak");
    let step = dir.join("k.step");
    scale_fixture::write_step(&step, n).unwrap();
    let t = Instant::now();
    let shape = OcctShape::import_step(&step).unwrap();
    let read = t.elapsed();
    let t = Instant::now();
    let solids = shape.explode_solids().unwrap();
    let explode = t.elapsed();
    let t = Instant::now();
    for s in &solids {
        s.tessellate_adaptive(1).unwrap();
    }
    let tess = t.elapsed();
    let t = Instant::now();
    for s in &solids {
        s.compute_mass_props().unwrap();
    }
    let mass = t.elapsed();
    println!("{n} solids: read {read:?}, explode {explode:?}, tessellate {tess:?}, mass props {mass:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
