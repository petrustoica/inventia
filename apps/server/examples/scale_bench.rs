//! End-to-end scale benchmark against a real node (TCP + vault + OCCT).
//!
//! `cargo run --release -p inventia-server --example scale_bench -- [solids] [instances] [drag_frames]`
fn main() {
    let args: Vec<usize> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let n = args.first().copied().unwrap_or(1000);
    let inst = args.get(1).copied().unwrap_or(240);
    let frames = args.get(2).copied().unwrap_or(100);
    let r = inventia_server::bench::run(n, inst, frames);
    r.print();
}
