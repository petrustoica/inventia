#![forbid(unsafe_code)]
//! End-to-end scale benchmark + soak harness against a REAL node (TCP, vault, OCCT kernel).
//!
//! Used by `examples/scale_bench.rs` and the `#[ignore]`d tests in `scale_tests.rs`:
//! `cargo run --release -p inventia-server --example scale_bench -- 1000`.

use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use inventia_protocol::{AssemblyInstance, ClientRequest, DocumentSnapshot, ServerResponse, write_frame};

use crate::scale_fixture::{self, ExpectedSolid, PlacementError};
use crate::{NodeHandle, ServerConfig, start_node};

/// Unique temp directory.
pub fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inv_bench_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
    ));
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn start_temp_node(dir: &Path) -> NodeHandle {
    start_node(ServerConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    })
    .expect("node starts")
}

/// Minimal desktop-client stand-in: raw frames with byte counts, Ping barriers.
pub struct BenchClient {
    s: TcpStream,
    pub bytes_in: u64,
}

/// Frames received for one call.
pub struct Reply {
    pub frames: Vec<ServerResponse>,
    pub bytes: u64,
    pub elapsed: Duration,
}

impl Reply {
    pub fn snapshot(&self) -> Option<&DocumentSnapshot> {
        self.frames.iter().rev().find_map(|f| match f {
            ServerResponse::Snapshot(s) => Some(&**s),
            _ => None,
        })
    }
    pub fn error(&self) -> Option<&str> {
        self.frames.iter().find_map(|f| match f {
            ServerResponse::Error { message } => Some(message.as_str()),
            _ => None,
        })
    }
}

impl BenchClient {
    pub fn connect(addr: SocketAddr) -> Self {
        let s = TcpStream::connect(addr).expect("connect");
        s.set_nodelay(true).ok();
        s.set_read_timeout(Some(Duration::from_secs(600))).ok();
        Self { s, bytes_in: 0 }
    }

    fn read_raw(&mut self) -> (ServerResponse, u64) {
        let mut len = [0u8; 4];
        self.s.read_exact(&mut len).expect("frame length");
        let n = u32::from_le_bytes(len) as usize;
        let mut buf = vec![0u8; n];
        self.s.read_exact(&mut buf).expect("frame body");
        let r: ServerResponse = bincode::deserialize(&buf).expect("decode frame");
        self.bytes_in += 4 + n as u64;
        (r, 4 + n as u64)
    }

    pub fn send(&mut self, req: &ClientRequest) {
        write_frame(&mut self.s, req).expect("send");
    }

    /// Send `req` + a Ping barrier; collect every frame up to the Pong.
    pub fn call(&mut self, req: ClientRequest) -> Reply {
        let t0 = Instant::now();
        self.send(&req);
        self.send(&ClientRequest::Ping);
        let mut frames = Vec::new();
        let mut bytes = 0;
        loop {
            let (r, b) = self.read_raw();
            if matches!(r, ServerResponse::Pong { .. }) {
                return Reply { frames, bytes, elapsed: t0.elapsed() };
            }
            bytes += b;
            frames.push(r);
        }
    }

    /// Creates a local document and opens it (engine requests need an open document).
    /// Returns its id.
    pub fn open_new_document(&mut self, name: &str) -> String {
        use inventia_protocol::cloud::{CloudRequest, CloudResponse, LOCAL_REMOTE_ID};
        let rep = self.call(ClientRequest::Cloud(CloudRequest::CreateDocument {
            name: name.into(),
            description: String::new(),
            remote_id: LOCAL_REMOTE_ID.into(),
            owner: None,
        }));
        let doc_id = rep
            .frames
            .iter()
            .find_map(|f| match f {
                ServerResponse::Cloud(CloudResponse::DocumentCreated(info)) => Some(info.doc_id.clone()),
                _ => None,
            })
            .expect("document created");
        self.open_document(&doc_id);
        doc_id
    }

    /// Opens document `doc_id` on its main branch.
    pub fn open_document(&mut self, doc_id: &str) -> Reply {
        use inventia_protocol::cloud::{CloudRequest, OpenTarget};
        let rep = self.call(ClientRequest::Cloud(CloudRequest::OpenDocument { doc_id: doc_id.into(), target: OpenTarget::Branch("main".into()) }));
        assert!(rep.snapshot().is_some(), "document opened");
        rep
    }

    /// Read frames until `pred` matches (no barrier), returning the bytes read.
    pub fn read_until(&mut self, mut pred: impl FnMut(&ServerResponse) -> bool) -> (ServerResponse, u64) {
        let mut total = 0;
        loop {
            let (r, b) = self.read_raw();
            total += b;
            if pred(&r) {
                return (r, total);
            }
        }
    }
}

/// Working set of this process in bytes (Windows: `tasklist`; Linux: `/proc/self/status`).
pub fn working_set_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        // "name","pid","session","#","12,345 K"
        let last = text.trim().rsplit("\",\"").next()?.trim_matches(['"', '\r', '\n', ' ']);
        let kb: String = last.chars().filter(char::is_ascii_digit).collect();
        kb.parse::<u64>().ok().map(|k| k * 1024)
    }
    #[cfg(not(windows))]
    {
        let s = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = s.lines().find(|l| l.starts_with("VmRSS:"))?;
        let kb: String = line.chars().filter(char::is_ascii_digit).collect();
        kb.parse::<u64>().ok().map(|k| k * 1024)
    }
}

fn vault_bytes(dir: &Path) -> u64 {
    ["node.sqlite3", "node.sqlite3-wal"]
        .iter()
        .filter_map(|f| std::fs::metadata(dir.join("node").join(f)).ok())
        .map(|m| m.len())
        .sum()
}

#[derive(Debug, Default)]
pub struct BenchReport {
    pub solids: usize,
    pub step_write_ms: f64,
    pub step_bytes: u64,
    pub import_ms: f64,
    pub import_reply_bytes: u64,
    pub kernel_rebuild_ms: f64,
    pub kernel_import_ms: f64,
    pub kernel_tessellate_ms: f64,
    pub parts: usize,
    pub max_center_err_mm: f64,
    pub max_size_err_mm: f64,
    pub worst_parts: Vec<PlacementError>,
    pub resnapshot_ms: f64,
    pub resnapshot_bytes: u64,
    pub rename_ms: f64,
    pub rename_bytes: u64,
    pub color_ms: f64,
    pub color_bytes: u64,
    pub visibility_ms: f64,
    pub visibility_bytes: u64,
    pub assembly_instances: usize,
    pub assembly_upsert_ms: f64,
    pub assembly_upsert_bytes: u64,
    pub assembly_snapshot_bytes: u64,
    pub drag_frames: usize,
    pub drag_frame_avg_ms: f64,
    pub drag_frame_max_ms: f64,
    pub drag_frame_avg_bytes: f64,
    pub drag_commit_ms: f64,
    pub vault_bytes_per_commit: f64,
    pub commit_roundtrip_ms: f64,
    pub working_set_before_mb: f64,
    pub working_set_after_mb: f64,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn part_bounds(s: &DocumentSnapshot) -> Vec<(inventia_math::DVec3, inventia_math::DVec3)> {
    s.parts
        .iter()
        .filter_map(|p| p.mesh.bounds.map(|b| (b.min.as_dvec3(), b.max.as_dvec3())))
        .collect()
}

/// Full scale run: `n` solids imported, `instances` assembly instances, `drag_frames` transient
/// drag frames.
pub fn run(n: usize, instances: usize, drag_frames: usize) -> BenchReport {
    let mut r = BenchReport { solids: n, working_set_before_mb: working_set_bytes().unwrap_or(0) as f64 / 1e6, ..Default::default() };
    let dir = temp_dir("scale");
    let step = dir.join(format!("scale_{n}.step"));
    let t0 = Instant::now();
    let expected: Vec<ExpectedSolid> = scale_fixture::write_step(&step, n).expect("write STEP");
    r.step_write_ms = ms(t0.elapsed());
    r.step_bytes = std::fs::metadata(&step).map(|m| m.len()).unwrap_or(0);

    let node = start_temp_node(&dir);
    let mut c = BenchClient::connect(node.local_addr);
    c.open_new_document("Scale bench");

    let rep = c.call(ClientRequest::ImportStep { path: step.to_string_lossy().into_owned() });
    r.import_ms = ms(rep.elapsed);
    r.import_reply_bytes = rep.bytes;
    let snap = rep.snapshot().cloned().unwrap_or_else(|| panic!("import failed: {:?}", rep.error()));
    r.parts = snap.parts.len();
    r.kernel_rebuild_ms = snap.metrics.total_ms;
    r.kernel_import_ms = snap.metrics.boolean_solid_ms;
    r.kernel_tessellate_ms = snap.metrics.tessellate_ms;
    let errs = scale_fixture::placement_errors(&part_bounds(&snap), &expected);
    r.max_center_err_mm = errs.iter().map(|e| e.center_err_mm).fold(0.0, f64::max);
    r.max_size_err_mm = errs.iter().map(|e| e.size_err_mm).fold(0.0, f64::max);
    let mut worst = errs.clone();
    worst.sort_by(|a, b| b.center_err_mm.total_cmp(&a.center_err_mm));
    r.worst_parts = worst.into_iter().take(5).collect();

    let rep = c.call(ClientRequest::GetSnapshot);
    r.resnapshot_ms = ms(rep.elapsed);
    r.resnapshot_bytes = rep.bytes;

    let p0 = snap.parts[0].part_id;
    let before = vault_bytes(&dir);
    let rep = c.call(ClientRequest::RenamePart { part_id: p0, name: "Renamed".into() });
    r.rename_ms = ms(rep.elapsed);
    r.rename_bytes = rep.bytes;
    let rep = c.call(ClientRequest::SetPartColor { part_ids: vec![p0], color_rgba: [0.2, 0.4, 0.8, 1.0] });
    r.color_ms = ms(rep.elapsed);
    r.color_bytes = rep.bytes;
    let rep = c.call(ClientRequest::SetPartVisibility { part_ids: vec![p0], visible: false });
    r.visibility_ms = ms(rep.elapsed);
    r.visibility_bytes = rep.bytes;
    // Vault growth / commit cost: 10 small commits.
    let t = Instant::now();
    for k in 0..10 {
        c.call(ClientRequest::RenamePart { part_id: p0, name: format!("Renamed {k}") });
    }
    r.commit_roundtrip_ms = ms(t.elapsed()) / 10.0;
    r.vault_bytes_per_commit = (vault_bytes(&dir).saturating_sub(before)) as f64 / 13.0;

    // Assembly with `instances` instances of the imported parts.
    let assy_tab = snap.tabs.iter().find(|t| t.kind.is_assembly()).map(|t| t.id).expect("assembly tab");
    let src_tab = snap.active_tab_id;
    c.call(ClientRequest::SelectTab { tab_id: assy_tab });
    let insts: Vec<AssemblyInstance> = (0..instances)
        .map(|k| {
            let p = &snap.parts[k % snap.parts.len()];
            AssemblyInstance {
                instance_id: 0,
                name: p.name.clone(),
                source_tab_id: src_tab,
                source_part_id: p.part_id,
                translation_mm: [(k % 20) as f64 * 80.0, (k / 20) as f64 * 80.0, 200.0],
                rotation_deg: [0.0; 3],
                visible: true,
                external_doc_path: None,
                config_overrides: Vec::new(),
                grounded: k == 0,
                source_version_tag: None,
                sub: None,
            }
        })
        .collect();
    r.assembly_instances = instances;
    let rep = c.call(ClientRequest::UpsertAssemblyInstances { instances: insts, fixed_instance_id: None });
    r.assembly_upsert_ms = ms(rep.elapsed);
    r.assembly_upsert_bytes = rep.bytes;
    let assy = rep.snapshot().cloned().expect("assembly snapshot");
    let rep = c.call(ClientRequest::GetSnapshot);
    r.assembly_snapshot_bytes = rep.bytes;

    // Transient drag frames (one round trip each, like a client waiting for its echo).
    let dragged = assy.assembly_instances.get(1).cloned().expect("instance");
    let mut times = Vec::with_capacity(drag_frames);
    let mut bytes = 0u64;
    for f in 0..drag_frames {
        let mut inst = dragged.clone();
        inst.translation_mm[0] += f as f64 * 0.5;
        let t = Instant::now();
        let rep = c.call(ClientRequest::DragAssemblyInstances { instances: vec![inst], dragged_ids: vec![dragged.instance_id], commit: false });
        times.push(ms(t.elapsed()));
        bytes += rep.bytes;
        assert!(rep.error().is_none(), "drag frame failed: {:?}", rep.error());
    }
    r.drag_frames = drag_frames;
    r.drag_frame_avg_ms = times.iter().sum::<f64>() / times.len().max(1) as f64;
    r.drag_frame_max_ms = times.iter().copied().fold(0.0, f64::max);
    r.drag_frame_avg_bytes = bytes as f64 / drag_frames.max(1) as f64;
    let mut inst = dragged.clone();
    inst.translation_mm[0] += 100.0;
    let rep = c.call(ClientRequest::DragAssemblyInstances { instances: vec![inst], dragged_ids: vec![dragged.instance_id], commit: true });
    r.drag_commit_ms = ms(rep.elapsed);

    r.working_set_after_mb = working_set_bytes().unwrap_or(0) as f64 / 1e6;
    drop(c);
    node.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    r
}

impl BenchReport {
    pub fn print(&self) {
        let kb = |b: u64| b as f64 / 1024.0;
        println!("scale benchmark: {} solids ({} parts imported)", self.solids, self.parts);
        println!("  STEP write                  {:>10.1} ms  {:>10.1} KB", self.step_write_ms, kb(self.step_bytes));
        println!("  ImportStep (+tess, commit)  {:>10.1} ms  {:>10.1} KB reply", self.import_ms, kb(self.import_reply_bytes));
        println!(
            "    kernel rebuild {:.1} ms (STEP read+explode+tess+mass {:.1} ms, final pass {:.1} ms)",
            self.kernel_rebuild_ms, self.kernel_import_ms, self.kernel_tessellate_ms
        );
        println!("  placement max center err    {:>10.4} mm  size err {:.4} mm", self.max_center_err_mm, self.max_size_err_mm);
        println!("  GetSnapshot after import    {:>10.1} ms  {:>10.1} KB", self.resnapshot_ms, kb(self.resnapshot_bytes));
        println!("  RenamePart                  {:>10.1} ms  {:>10.1} KB", self.rename_ms, kb(self.rename_bytes));
        println!("  SetPartColor                {:>10.1} ms  {:>10.1} KB", self.color_ms, kb(self.color_bytes));
        println!("  SetPartVisibility           {:>10.1} ms  {:>10.1} KB", self.visibility_ms, kb(self.visibility_bytes));
        println!("  small commit round trip     {:>10.1} ms  vault +{:.1} KB/commit", self.commit_roundtrip_ms, self.vault_bytes_per_commit / 1024.0);
        println!(
            "  {} assembly instances upsert {:>8.1} ms  {:>10.1} KB; assembly GetSnapshot {:.1} KB",
            self.assembly_instances,
            self.assembly_upsert_ms,
            kb(self.assembly_upsert_bytes),
            kb(self.assembly_snapshot_bytes)
        );
        println!(
            "  {} drag frames (commit=false) avg {:.2} ms, max {:.2} ms, {:.0} B/frame; release {:.1} ms",
            self.drag_frames, self.drag_frame_avg_ms, self.drag_frame_max_ms, self.drag_frame_avg_bytes, self.drag_commit_ms
        );
        println!("  working set {:.0} MB -> {:.0} MB", self.working_set_before_mb, self.working_set_after_mb);
        for w in &self.worst_parts {
            println!("    part #{:<5} <- solid {:<5} center err {:.4} mm size err {:.4} mm", w.part_index, w.source_index, w.center_err_mm, w.size_err_mm);
        }
    }
}
