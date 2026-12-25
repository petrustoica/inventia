#![forbid(unsafe_code)]
//! Times opening one document of a COPY of a node database, tab by tab and feature by feature:
//! `cargo run --release -p inventia-server --example open_bench -- <copy.sqlite3> <document name> [tab name part]`.

use std::time::Instant;

use inventia_protocol::StudioTabKind;
use inventia_server::ServerEngine;
use inventia_vault::Vault;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [db, name, rest @ ..] = args.as_slice() else {
        eprintln!("usage: open_bench <copy.sqlite3> <document name> [tab name part] [cache file]");
        std::process::exit(2);
    };
    let vault = Vault::open(db.as_ref()).expect("open the database");
    let doc = vault.list_documents().expect("documents").into_iter().find(|d| &d.name == name).expect("no such document");
    let head = vault.branch_head(&doc.doc_id, &doc.default_branch).expect("branch").expect("no commit");
    let state = vault.state_at(&head).expect("state");
    let cache = rest.get(1).and_then(|p| inventia_server::geometry_cache::open(p.as_ref()));
    let all = Instant::now();
    for tab in state.tabs.iter().filter(|t| t.kind == StudioTabKind::PartStudio && rest.first().is_none_or(|p| t.name.contains(p.as_str()))) {
        let mut one = state.clone();
        one.tabs = vec![tab.clone()];
        one.active_tab_id = tab.id;
        let t = Instant::now();
        let mut kernel = Box::new(inventia_kernel::OcctKernel::default());
        kernel.use_cache(cache.clone());
        let mut engine = ServerEngine::outline(&one, None, [(tab.id, kernel)].into());
        engine.build(tab.id, &|_| {});
        let m = &engine.tabs[0].metrics;
        println!(
            "\n{}: {:.2} s, {} features, {} parts (solids {:.2} s, meshes {:.2} s) {}",
            tab.name,
            t.elapsed().as_secs_f64(),
            tab.features.len(),
            engine.tabs[0].parts.len(),
            m.boolean_solid_ms / 1e3,
            m.tessellate_ms / 1e3,
            engine.tabs[0].last_error.as_deref().unwrap_or("")
        );
        for p in &engine.tabs[0].parts {
            println!("  part {} {}: {:.3} mm3, {} faces", p.part_id, p.name, p.mass_props.volume_mm3, p.mesh.faces.len());
        }
        let mut slow: Vec<_> = m.feature_timings.iter().collect();
        slow.sort_by(|a, b| b.duration_ms.total_cmp(&a.duration_ms));
        for f in slow.iter().take(8) {
            println!("  {:9.0} ms  {}", f.duration_ms, f.name);
        }
    }
    println!("\nall: {:.2} s", all.elapsed().as_secs_f64());
    if let Some(c) = cache {
        use std::sync::atomic::Ordering::Relaxed;
        println!("cache: {} found, {} not, {} shapes read", c.hits.load(Relaxed), c.misses.load(Relaxed), c.shapes_read.load(Relaxed));
        let t = Instant::now();
        c.flush(std::time::Duration::from_secs(60));
        println!("written after {:.2} s more", t.elapsed().as_secs_f64());
    }
}
