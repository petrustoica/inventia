---
name: rust-compiler-oracle
description: Enforces unsafe_code restrictions, OCCT FFI .lib/.dll build.rs staging (preventing LNK1181), and deterministic Rust compilation verification across the workspace.
---

# Rust Compiler Oracle

## Verified Invariants

1. **Workspace `unsafe_code` Policy**:
   - `inventia-math`, `inventia-protocol`, `inventia-vault`, `inventia-script`, `inventia-server`, `inventia-render`, and `inventia-client` declare `#![forbid(unsafe_code)]` at crate root.
   - `crates/kernel/src/lib.rs` declares `#![deny(unsafe_code)]`, and `#![allow(unsafe_code)]` is isolated strictly to `crates/kernel/src/occt_ffi.rs`, where every raw C++ pointer/buffer is paired with `Drop` or `occt_free_{shape,error,mesh,shape_array}`.
2. **OCCT 8.0.2 MSVC Linker & DLL Staging (`crates/kernel/build.rs`)**:
   - `build.rs` compiles `csrc/occt_{wire,ops,mesh}.cpp` (`/EHsc`, C++17) into `inventia_occt_shim` against `OCCT_ROOT` (defaulting to `vendor/occt/opencascade-8.0.2-vc14-64`).
   - Copies 17 required OCCT `.lib` files and runtime `.dll`s (`TK*.dll`, `tbb12.dll`, `jemalloc.dll`, etc.) into `$OUT_DIR/occt_bin` (and DLLs into `target/<profile>` and `target/<profile>/deps`), emitting `cargo:rustc-link-search=native` for both `lib_dir` and `$OUT_DIR/occt_bin` to prevent `LNK1181`.
   - Never bypass `$OUT_DIR/occt_bin` staging in `build.rs`.
3. **Compilation Verification Commands**:
   ```powershell
   # 1. Stage prebuilt OpenCASCADE 8.0.2 SDK (if not already present)
   python deploy/setup_occt.py

   # 2. Type-check all workspace crates and targets
   cargo check --workspace --all-targets

   # 3. Run all workspace tests
   cargo test --workspace

   # 4. Build release binaries
   cargo build --release --workspace
   ```
