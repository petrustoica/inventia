//! Compiles the C++17 OCCT shim and links OpenCASCADE 8.0.2.
//!
//! Windows (MSVC): prebuilt SDK `win64/vc14/{lib,bin}`; `.lib` files and runtime DLLs are staged
//! into `$OUT_DIR/occt_bin` (never bypass this: `LNK1181 TKernel.lib`).
//! Linux: SDK built from source by `python deploy/setup_occt.py` (`include/opencascade`, `lib/`);
//! the `libTK*.so*` files are staged into `$OUT_DIR/occt_bin`, `target/<profile>` and
//! `target/<profile>/deps`.

use std::env;
use std::path::{Path, PathBuf};

/// The 22 OCCT toolkits the shim links.
const TOOLKITS: [&str; 22] = [
    "TKernel",
    "TKMath",
    "TKG2d",
    "TKG3d",
    "TKGeomBase",
    "TKBRep",
    "TKGeomAlgo",
    "TKTopAlgo",
    "TKPrim",
    "TKBO",
    "TKBool",
    "TKShHealing",
    "TKFillet",
    "TKOffset",
    "TKMesh",
    "TKHLR",
    "TKXSBase",
    "TKDESTEP",
    // XCAF documents for STEP part names, colours and materials.
    "TKCDF",
    "TKLCAF",
    "TKCAF",
    "TKXCAF",
];

fn copy_file_if_differ(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let should_copy = match (src.metadata(), dst.metadata()) {
        (Ok(sm), Ok(dm)) => sm.len() != dm.len(),
        (Ok(_), Err(_)) => true,
        _ => false,
    };
    if should_copy {
        let _ = std::fs::copy(src, dst);
    }
}

fn copy_dlls_if_differ(src_dir: &Path, dst_dir: &Path) {
    if !src_dir.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(dst_dir);
    if let Ok(entries) = std::fs::read_dir(src_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.ends_with(".dll") && !s.contains("_debug") {
                    let dst = dst_dir.join(&name);
                    copy_file_if_differ(&path, &dst);
                }
            }
        }
    }
}

/// Hash of everything that decides what the engine computes: its sources and those of the crates
/// it computes with. Results kept on disk are only used by the engine that made them.
fn engine_hash() -> String {
    let mut files = Vec::new();
    let mut dirs = vec![PathBuf::from("csrc"), PathBuf::from("src"), PathBuf::from("../math/src")];
    for d in &dirs {
        println!("cargo:rerun-if-changed={}", d.display());
    }
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            // How parts stand in an assembly changes no part: what was computed stays valid.
            if p.file_stem().is_some_and(|n| n == "assembly_solver") {
                continue;
            }
            if p.is_dir() { dirs.push(p) } else { files.push(p) }
        }
    }
    files.sort();
    let mut h = blake3::Hasher::new();
    for f in files {
        h.update(&std::fs::read(&f).unwrap_or_default());
    }
    h.update(env::var("TARGET").unwrap_or_default().as_bytes());
    h.finalize().to_hex()[..32].to_string()
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=INVENTIA_ENGINE_HASH={}", engine_hash());
    println!("cargo:rerun-if-changed=csrc/occt_common.h");
    println!("cargo:rerun-if-changed=csrc/occt_c_api.h");
    println!("cargo:rerun-if-changed=csrc/occt_naming.h");
    println!("cargo:rerun-if-changed=csrc/occt_wire.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_ops.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_mesh.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_drawing.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_refs.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_surfaces.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_sheet.cpp");
    println!("cargo:rerun-if-changed=csrc/occt_crash.cpp");
    println!("cargo:rerun-if-env-changed=OCCT_ROOT");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let workspace_root = manifest_dir.parent().unwrap().parent().unwrap().to_path_buf();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    match target_os.as_str() {
        "windows" => build_windows(&workspace_root),
        "linux" => build_linux(&workspace_root),
        other => panic!(
            "inventia-kernel links OpenCASCADE on Windows (MSVC prebuilt SDK) and Linux (SDK built by `python deploy/setup_occt.py`) only; target OS `{other}` is not supported."
        ),
    }
}

fn compile_shim(inc_dir: &Path) {
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .flag_if_supported("/EHsc")
        .include(inc_dir)
        .include("csrc")
        .file("csrc/occt_wire.cpp")
        .file("csrc/occt_ops.cpp")
        .file("csrc/occt_mesh.cpp")
        .file("csrc/occt_drawing.cpp")
        .file("csrc/occt_refs.cpp")
        .file("csrc/occt_surfaces.cpp")
        .file("csrc/occt_sheet.cpp")
        .file("csrc/occt_crash.cpp")
        .warnings(false)
        .compile("inventia_occt_shim");
}

/// `($OUT_DIR, $OUT_DIR/occt_bin)`; creates `occt_bin` and writes the workspace root stamp.
fn out_bin_dir(workspace_root: &Path) -> (PathBuf, PathBuf) {
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let out_bin = out_dir.join("occt_bin");
    std::fs::create_dir_all(&out_bin).expect("create OUT_DIR/occt_bin");
    let _ = std::fs::write(out_bin.join("workspace_root.stamp"), workspace_root.display().to_string());
    (out_dir, out_bin)
}

fn missing_sdk(occt_root: &Path) -> ! {
    panic!(
        "OpenCASCADE SDK not found at {}. Run `python deploy/setup_occt.py` first (or set OCCT_ROOT).",
        occt_root.display()
    );
}

fn build_windows(workspace_root: &Path) {
    let occt_root = env::var("OCCT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root.join("vendor").join("occt").join("opencascade-8.0.2-vc14-64"));

    let inc_dir = occt_root.join("inc");
    let lib_dir = occt_root.join("win64").join("vc14").join("lib");
    let bin_dir = occt_root.join("win64").join("vc14").join("bin");

    println!("cargo:rerun-if-changed={}", lib_dir.display());

    if !inc_dir.join("Standard_Version.hxx").exists() {
        missing_sdk(&occt_root);
    }

    compile_shim(&inc_dir);

    let (out_dir, out_bin) = out_bin_dir(workspace_root);

    let mut bin_dirs = vec![bin_dir.clone()];
    if let Ok(entries) = std::fs::read_dir(&occt_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let s = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                if s.contains("3rdparty") {
                    let sub_bin = p.join("win64").join("vc14").join("bin");
                    if sub_bin.exists() { bin_dirs.push(sub_bin); }
                    let direct_bin = p.join("bin");
                    if direct_bin.exists() { bin_dirs.push(direct_bin); }
                }
            }
        }
    }

    for b_dir in &bin_dirs {
        copy_dlls_if_differ(b_dir, &out_bin);
    }

    let msvc_runtime_dlls = [
        "vcruntime140.dll",
        "vcruntime140_1.dll",
        "msvcp140.dll",
        "msvcp140_1.dll",
        "msvcp140_2.dll",
        "concrt140.dll",
        "vcomp140.dll",
    ];
    let sys_root = env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let sys32_dir = PathBuf::from(sys_root).join("System32");
    for dll_name in &msvc_runtime_dlls {
        let src_dll = sys32_dir.join(dll_name);
        if src_dll.is_file() {
            copy_file_if_differ(&src_dll, &out_bin.join(dll_name));
        }
    }

    if let Some(profile_dir) = out_dir.ancestors().nth(3) {
        let profile_path = profile_dir.to_path_buf();
        let deps_path = profile_path.join("deps");
        for b_dir in &bin_dirs {
            copy_dlls_if_differ(b_dir, &profile_path);
            copy_dlls_if_differ(b_dir, &deps_path);
        }
        for dll_name in &msvc_runtime_dlls {
            let src_dll = sys32_dir.join(dll_name);
            if src_dll.is_file() {
                copy_file_if_differ(&src_dll, &profile_path.join(dll_name));
                copy_file_if_differ(&src_dll, &deps_path.join(dll_name));
            }
        }
    }

    for tk in TOOLKITS {
        let lib_filename = format!("{tk}.lib");
        let src_lib = lib_dir.join(&lib_filename);
        let dst_lib = out_bin.join(&lib_filename);
        if src_lib.exists() && (!dst_lib.exists() || dst_lib.metadata().map(|m| m.len()).unwrap_or(0) == 0) {
            let _ = std::fs::copy(&src_lib, &dst_lib);
        }
    }

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-search=native={}", out_bin.display());

    for tk in TOOLKITS {
        println!("cargo:rustc-link-lib=dylib={tk}");
    }
}

/// OCCT toolkit shared libraries (`libTKernel.so`, `libTKernel.so.8.0`, `libTKernel.so.8.0.2`).
fn is_linux_occt_lib(name: &str) -> bool {
    name.starts_with("libTK") && (name.ends_with(".so") || name.contains(".so."))
}

/// Copies the OCCT shared libraries of `src_dir` into `dst_dir`, recreating symlinks
/// (`libTKernel.so -> libTKernel.so.8.0 -> ...`) instead of duplicating the files.
#[cfg(unix)]
fn stage_shared_libs(src_dir: &Path, dst_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(src_dir) else { return };
    let _ = std::fs::create_dir_all(dst_dir);
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_linux_occt_lib(&name.to_string_lossy()) {
            continue;
        }
        let src = entry.path();
        let dst = dst_dir.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(&src) else { continue };
        if meta.file_type().is_symlink() {
            let Ok(target) = std::fs::read_link(&src) else { continue };
            if std::fs::read_link(&dst).ok().as_deref() == Some(target.as_path()) {
                continue;
            }
            let _ = std::fs::remove_file(&dst);
            let _ = std::os::unix::fs::symlink(&target, &dst);
        } else if meta.is_file() {
            if std::fs::symlink_metadata(&dst).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
                let _ = std::fs::remove_file(&dst);
            }
            copy_file_if_differ(&src, &dst);
        }
    }
}

/// A Linux target built on a non-Unix host: copy the files (symlinks followed).
#[cfg(not(unix))]
fn stage_shared_libs(src_dir: &Path, dst_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(src_dir) else { return };
    let _ = std::fs::create_dir_all(dst_dir);
    for entry in entries.flatten() {
        let name = entry.file_name();
        if is_linux_occt_lib(&name.to_string_lossy()) {
            copy_file_if_differ(&entry.path(), &dst_dir.join(&name));
        }
    }
}

fn build_linux(workspace_root: &Path) {
    let occt_root = env::var("OCCT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| workspace_root.join("vendor").join("occt").join("opencascade-8.0.2-linux-x64"));

    // The CMake "Unix" install layout puts the headers in include/opencascade; `inc/` also works.
    let inc_dir = [occt_root.join("include").join("opencascade"), occt_root.join("inc")]
        .into_iter()
        .find(|d| d.join("Standard_Version.hxx").exists())
        .unwrap_or_else(|| missing_sdk(&occt_root));
    let lib_dir = occt_root.join("lib");
    if !lib_dir.join("libTKernel.so").exists() {
        panic!(
            "OpenCASCADE shared libraries not found in {} (no libTKernel.so). Run `python deploy/setup_occt.py` first (or set OCCT_ROOT).",
            lib_dir.display()
        );
    }

    println!("cargo:rerun-if-changed={}", lib_dir.display());

    compile_shim(&inc_dir);

    let (out_dir, out_bin) = out_bin_dir(workspace_root);
    stage_shared_libs(&lib_dir, &out_bin);
    if let Some(profile_dir) = out_dir.ancestors().nth(3) {
        stage_shared_libs(&lib_dir, profile_dir);
        stage_shared_libs(&lib_dir, &profile_dir.join("deps"));
    }

    // `out_bin` lies inside the target dir, so `cargo run` / `cargo test` put it on
    // LD_LIBRARY_PATH; the binaries also get a `$ORIGIN` rpath (apps/server/build.rs).
    println!("cargo:rustc-link-search=native={}", out_bin.display());
    println!("cargo:rustc-link-search=native={}", lib_dir.display());

    for tk in TOOLKITS {
        println!("cargo:rustc-link-lib=dylib={tk}");
    }
}
