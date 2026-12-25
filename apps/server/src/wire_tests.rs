//! [wire] Mesh transfer-once (per-connection ledger), RequestMeshes, light responses and a
//! synthetic large-model scale test.

use std::time::Instant;

use inventia_math::{Aabb3, Vec3};
use inventia_protocol::{
    AssemblyInstance, BRepSceneMesh, ClientRequest, EdgePolyline, PartBody, ServerResponse, SharedMesh,
};

use crate::mesh_ledger::MeshLedger;
use crate::ServerEngine;

/// Grid mesh with `n*n*2` triangles, unique per `seed`.
fn grid_mesh(n: usize, seed: u32) -> BRepSceneMesh {
    let mut m = BRepSceneMesh::default();
    let off = seed as f32 * 0.001;
    for j in 0..=n {
        for i in 0..=n {
            m.positions_mm.push([i as f32 + off, j as f32, off]);
            m.normals.push([0.0, 0.0, 1.0]);
            m.vertex_face_ids.push(seed * 10_000 + 1);
        }
    }
    let w = (n + 1) as u32;
    for j in 0..n as u32 {
        for i in 0..n as u32 {
            let a = j * w + i;
            m.indices.extend_from_slice(&[a, a + 1, a + w, a + 1, a + w + 1, a + w]);
        }
    }
    m.edges.push(EdgePolyline { edge_id: seed * 10_000 + 1, part_id: seed, local_edge_index: 1, points_mm: vec![[0.0; 3], [n as f32, 0.0, 0.0]] });
    m.bounds = Some(Aabb3 { min: Vec3::new(off, 0.0, off), max: Vec3::new(n as f32 + off, n as f32, off) });
    m
}

fn part(id: u32, mesh: BRepSceneMesh) -> PartBody {
    PartBody {
        part_id: id,
        name: format!("P{id}"),
        color_rgba: [0.5; 4],
        visible: true,
        mesh: mesh.into(),
        material: None,
        mass_props: Default::default(),
        transparent: false,
        mate_references: Vec::new(),
        info: Default::default(),
    }
}

/// Engine whose first Part Studio holds `count` synthetic parts (no kernel evaluation).
fn synthetic_engine(count: usize, grid: usize) -> ServerEngine {
    let mut e = ServerEngine::default();
    let idx = e.tab_index(1);
    e.tabs[idx].parts = (1..=count as u32).map(|i| part(i, grid_mesh(grid, i))).collect();
    e
}

fn send(ledger: &mut MeshLedger, resp: ServerResponse) -> (ServerResponse, usize) {
    let mut r = resp;
    ledger.prepare(&mut r);
    let n = bincode::serialize(&r).unwrap().len();
    (r, n)
}

fn snap_resp(e: &ServerEngine, tab: u64) -> ServerResponse {
    ServerResponse::Snapshot(Box::new(e.snapshot_for_tab(tab, 1)))
}

fn parts_of(r: &ServerResponse) -> &[PartBody] {
    match r {
        ServerResponse::Snapshot(s) => &s.parts,
        other => panic!("not a snapshot: {other:?}"),
    }
}

#[test]
fn second_snapshot_stubs_unchanged_meshes_and_new_connection_gets_full() {
    let e = synthetic_engine(20, 30);
    let mut conn_a = MeshLedger::new();
    let (r1, full_bytes) = send(&mut conn_a, snap_resp(&e, 1));
    assert!(parts_of(&r1).iter().all(|p| !p.mesh.is_stub() && !p.mesh.positions_mm.is_empty()));

    // (a) same connection: only stubs, tiny frame, hashes / bounds / counts kept.
    let (r2, stub_bytes) = send(&mut conn_a, snap_resp(&e, 1));
    for (p, orig) in parts_of(&r2).iter().zip(&e.tabs[0].parts) {
        assert!(p.mesh.is_stub());
        assert!(p.mesh.positions_mm.is_empty() && p.mesh.indices.is_empty() && p.mesh.edges.is_empty());
        assert_eq!(p.mesh.content_hash(), orig.mesh.content_hash());
        assert_eq!(p.mesh.bounds, orig.mesh.bounds);
        assert_eq!(p.mesh.stub_info().unwrap().index_count as usize, orig.mesh.indices.len());
    }
    assert!(stub_bytes * 20 < full_bytes, "stub snapshot {stub_bytes} B vs full {full_bytes} B");
    // Wire roundtrip keeps the stub semantics.
    let back: ServerResponse = bincode::deserialize(&bincode::serialize(&r2).unwrap()).unwrap();
    assert!(parts_of(&back).iter().all(|p| p.mesh.is_stub() && p.mesh.content_hash() != 0));

    // (b) a new connection (or a reconnect) starts empty: full meshes.
    let mut conn_b = MeshLedger::new();
    let (r3, bytes_b) = send(&mut conn_b, snap_resp(&e, 1));
    assert!(parts_of(&r3).iter().all(|p| !p.mesh.is_stub()));
    assert_eq!(bytes_b, full_bytes);
}

#[test]
fn request_meshes_serves_stubbed_meshes() {
    let e = synthetic_engine(5, 10);
    let mut ledger = MeshLedger::new();
    let _ = send(&mut ledger, snap_resp(&e, 1));
    let h3 = e.tabs[0].parts[2].mesh.content_hash();
    let h_unknown = 0xdead_beef_u128;

    // Ledger path (what the node's dispatch does first).
    let (found, missing) = ledger.take_requested(&[h3, h_unknown]);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].content_hash(), h3);
    assert_eq!(missing, vec![h_unknown]);
    assert!(!ledger.knows(h3), "requested hash is forgotten (client lacks it)");
    // The answer is sent in full and recorded again.
    let (resp, _) = send(&mut ledger, ServerResponse::Meshes { meshes: found });
    match &resp {
        ServerResponse::Meshes { meshes } => assert!(!meshes[0].is_stub() && !meshes[0].positions_mm.is_empty()),
        other => panic!("{other:?}"),
    }
    assert!(ledger.knows(h3));

    // Engine fallback (RequestMeshes through the request handler).
    let mut e = e;
    match e.handle_request(ClientRequest::RequestMeshes { hashes: vec![h3, h_unknown] }) {
        ServerResponse::Meshes { meshes } => {
            assert_eq!(meshes.len(), 1);
            assert_eq!(*meshes[0], *e.tabs[0].parts[2].mesh);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn geometry_change_of_one_part_resends_only_that_mesh() {
    let mut e = synthetic_engine(10, 12);
    let mut ledger = MeshLedger::new();
    let _ = send(&mut ledger, snap_resp(&e, 1));
    let full_before = ledger.full_sent;
    // New tessellation of part 4 only; every other part keeps its Arc (as after a rebuild).
    e.tabs[0].parts[3].mesh = SharedMesh::new(grid_mesh(12, 999));
    let (r, _) = send(&mut ledger, snap_resp(&e, 1));
    let full: Vec<u32> = parts_of(&r).iter().filter(|p| !p.mesh.is_stub()).map(|p| p.part_id).collect();
    assert_eq!(full, vec![4]);
    assert_eq!(ledger.full_sent, full_before + 1);
}

#[test]
fn identical_content_from_a_fresh_tessellation_is_still_deduplicated() {
    // A rebuild produces new allocations with the same content: same hash -> stub.
    let mut e = synthetic_engine(3, 8);
    let mut ledger = MeshLedger::new();
    let _ = send(&mut ledger, snap_resp(&e, 1));
    for (i, p) in e.tabs[0].parts.iter_mut().enumerate() {
        p.mesh = SharedMesh::new(grid_mesh(8, i as u32 + 1));
    }
    let (r, _) = send(&mut ledger, snap_resp(&e, 1));
    assert!(parts_of(&r).iter().all(|p| p.mesh.is_stub()));
}

#[test]
fn real_kernel_rebuild_keeps_mesh_hashes_stable() {
    let mut e = ServerEngine::default();
    e.load_demo_bracket();
    assert!(!e.tabs[0].parts.is_empty());
    let hashes: Vec<u128> = e.tabs[0].parts.iter().map(|p| p.mesh.content_hash()).collect();
    let mut ledger = MeshLedger::new();
    let _ = send(&mut ledger, snap_resp(&e, 1));
    e.rebuild(); // full re-tessellation
    let again: Vec<u128> = e.tabs[0].parts.iter().map(|p| p.mesh.content_hash()).collect();
    assert_eq!(hashes, again, "OCCT tessellation must be deterministic for dedupe to work");
    let (r, bytes) = send(&mut ledger, snap_resp(&e, 1));
    assert!(parts_of(&r).iter().all(|p| p.mesh.is_stub()));
    assert!(bytes < 64 * 1024, "{bytes} B");
    // Snapshots carry a bounds-only scene (fit-all) and never the merged mesh.
    if let ServerResponse::Snapshot(s) = &r {
        assert!(s.scene.indices.is_empty() && s.scene.bounds.is_some());
    }
}

#[test]
fn assembly_catalog_meshes_are_deduplicated_and_shared() {
    let mut e = synthetic_engine(4, 10);
    let assy = e.tabs.iter().find(|t| t.is_assembly).unwrap().id;
    let ai = e.tab_index(assy);
    for k in 0..50u64 {
        e.tabs[ai].assembly_instances.push(AssemblyInstance {
            instance_id: 1000 + k,
            name: format!("I{k}"),
            source_tab_id: 1,
            source_part_id: 1 + (k % 2) as u32,
            translation_mm: [k as f64, 0.0, 0.0],
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
            sub: None,
        });
    }
    let snap = e.snapshot_for_tab(assy, 1);
    let with_mesh: Vec<&inventia_protocol::CatalogPartEntry> = snap.part_catalog.iter().filter(|c| !c.part.mesh.is_empty()).collect();
    assert_eq!(with_mesh.len(), 2, "only referenced parts carry geometry");
    assert!(SharedMesh::ptr_eq(&with_mesh[0].part.mesh, &e.tabs[0].parts[0].mesh), "catalog shares the Arc");
    let mut ledger = MeshLedger::new();
    let _ = send(&mut ledger, ServerResponse::Snapshot(Box::new(snap)));
    let (r, _) = send(&mut ledger, snap_resp(&e, assy));
    if let ServerResponse::Snapshot(s) = &r {
        assert!(s.part_catalog.iter().all(|c| c.part.mesh.is_empty() || c.part.mesh.is_stub()));
    }
}

/// 2,000 parts x ~2k triangles: a mutation without geometry change must stay cheap.
#[test]
fn scale_2000_parts_no_geometry_change_is_small_and_fast() {
    const PARTS: usize = 2000;
    const GRID: usize = 32; // 2 * 32 * 32 = 2048 triangles per part
    let mut e = synthetic_engine(PARTS, GRID);
    let mut ledger = MeshLedger::new();

    let t0 = Instant::now();
    let (_, first_bytes) = send(&mut ledger, snap_resp(&e, 1));
    let first_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Geometry-free mutation (rename a part) then a snapshot for the same connection.
    let _ = e.handle_request(ClientRequest::RenameTab { tab_id: 1, name: "Renamed".into() });
    let t1 = Instant::now();
    let snap = snap_resp(&e, 1);
    let build_ms = t1.elapsed().as_secs_f64() * 1000.0;
    let t2 = Instant::now();
    let (r, bytes) = send(&mut ledger, snap);
    let ser_ms = t2.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "[scale] {PARTS} parts: first snapshot {:.1} MiB in {first_ms:.0} ms; no-geometry snapshot {} KiB, build {build_ms:.1} ms, stub+serialize {ser_ms:.1} ms",
        first_bytes as f64 / (1 << 20) as f64,
        bytes / 1024
    );
    assert!(parts_of(&r).iter().all(|p| p.mesh.is_stub()));
    assert!(first_bytes > 100 << 20, "the full model really is large ({first_bytes} B)");
    // ~0.5 KB of metadata per part remains (name, colour, mass props, catalog entry): ~1 MiB
    // for 2,000 parts versus >100 MiB of geometry.
    assert!(bytes < 2 << 20 && bytes * 50 < first_bytes, "no-geometry snapshot must be small: {bytes} B");
    assert!(build_ms + ser_ms < 500.0, "build {build_ms:.1} ms + serialize {ser_ms:.1} ms");
}

#[test]
fn connection_writer_dedupes_meshes_on_the_wire() {
    let e = synthetic_engine(8, 16);
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(snap_resp(&e, 1)).unwrap();
    drop(tx);
    let mut buf: Vec<u8> = Vec::new();
    let ledger = std::sync::Mutex::new(MeshLedger::new());
    crate::node::run_conn_writer(rx, &mut buf, &ledger);
    // Second snapshot in a later batch (back-to-back queued snapshots are coalesced).
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(snap_resp(&e, 1)).unwrap();
    drop(tx);
    crate::node::run_conn_writer(rx, &mut buf, &ledger);
    let mut cur = std::io::Cursor::new(buf);
    let first: ServerResponse = inventia_protocol::read_frame(&mut cur).unwrap();
    let second: ServerResponse = inventia_protocol::read_frame(&mut cur).unwrap();
    assert!(parts_of(&first).iter().all(|p| !p.mesh.is_stub() && !p.mesh.indices.is_empty()));
    assert!(parts_of(&second).iter().all(|p| p.mesh.is_stub() && p.mesh.indices.is_empty()));
    for (a, b) in parts_of(&first).iter().zip(parts_of(&second)) {
        assert_eq!(a.mesh.content_hash(), b.mesh.content_hash());
    }
}
