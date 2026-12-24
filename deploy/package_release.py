#!/usr/bin/env python3
"""Build release binaries and package a standalone folder + ZIP.

Usage:  python deploy/package_release.py [--output-dir DIR]   (default: dist/)

Output: <DIR>/inventia-<os>-x64/ (inventia-client, inventia-server, OpenCASCADE + 3rdparty runtime
libraries, README.txt) and <DIR>/inventia-<os>-x64.zip. Run deploy/setup_occt.py first (or set
OCCT_ROOT). Honours CARGO_TARGET_DIR.
"""

from __future__ import annotations

import argparse
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import (  # noqa: E402
    BINARIES,
    EXE,
    IS_WINDOWS,
    REPO_ROOT,
    cargo_build_release,
    fail,
    fresh_dir,
    is_runtime_library,
    log,
    occt_bin_dir,
    occt_root,
    size_mb,
    stage_documents,
    zip_dir,
)

CRITICAL_WINDOWS = ("TKG2d.dll", "TKG3d.dll", "TKernel.dll", "TKMath.dll", "TKBRep.dll", "TKDESTEP.dll", "tbb12.dll")
DEBUG_CRT_MARKERS = (b"vcruntime140d.dll", b"ucrtbased.dll")

README_TXT = """============================================================
  INVENTIA CAD - Real-Time Parametric 3D CAD & CAE
============================================================

QUICKSTART:
  1. Extract this entire folder (do NOT run directly from inside the zip file).
  2. Run `inventia-client{exe}` to launch the CAD viewport.

ARCHITECTURE:
  - inventia-client{exe}: GPU CAD viewport UI (wgpu / WGSL / egui)
  - inventia-server{exe}: Headless OpenCASCADE geometry node (auto-spawned by the client)

REQUIREMENTS (Windows):
  - Windows 10 or 11 (64-bit)
  - If a missing MSVC runtime error appears on a clean machine, install the Microsoft Visual C++
    2015-2022 Redistributable (x64): https://aka.ms/vs/17/release/vc_redist.x64.exe
"""


def platform_tag() -> str:
    return {"win32": "windows", "darwin": "macos"}.get(sys.platform, "linux")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    ap.add_argument("--output-dir", type=Path, default=REPO_ROOT / "dist")
    args = ap.parse_args()
    out_dir = args.output_dir.resolve()

    occt_bin = occt_bin_dir(occt_root())
    if not occt_bin.is_dir():
        fail(f"OpenCASCADE runtime libraries not found at {occt_bin}. Run deploy/setup_occt.py first (or set OCCT_ROOT).")

    release = cargo_build_release()
    name = f"inventia-{platform_tag()}-x64"
    bundle = fresh_dir(out_dir / name)
    zip_path = out_dir / f"{name}.zip"

    log("Copying executables...")
    for b in BINARIES:
        shutil.copy2(release / f"{b}{EXE}", bundle)

    log("Copying OpenCASCADE & 3rdparty runtime libraries...")
    for lib in sorted(occt_bin.iterdir()):
        if lib.is_file() and is_runtime_library(lib.name):
            shutil.copy2(lib, bundle)

    # Prefer the release jemalloc (the bin dir may hold a debug copy).
    jemalloc = REPO_ROOT / "vendor" / "3rdparty" / "3rdparty-vc14-64" / "jemalloc-vc14-64" / "bin" / "jemalloc.dll"
    if jemalloc.is_file():
        shutil.copy2(jemalloc, bundle / "jemalloc.dll")

    if IS_WINDOWS:
        missing = [d for d in CRITICAL_WINDOWS if not (bundle / d).is_file()]
        if missing:
            fail(f"critical libraries missing from {bundle}: {', '.join(missing)}")
        for dll in bundle.glob("*.dll"):
            data = dll.read_bytes()
            if any(m in data for m in DEBUG_CRT_MARKERS):
                fail(f"{dll.name} imports the debug C runtime (vcruntime140d / ucrtbased)")

    stage_documents(bundle)
    (bundle / "README.txt").write_text(README_TXT.format(exe=EXE), encoding="utf-8")

    log("Creating ZIP archive...")
    zip_dir(bundle, zip_path)
    log("Created standalone bundle:")
    log(f"  Folder: {bundle}")
    log(f"  ZIP:    {zip_path} ({size_mb(zip_path)})")


if __name__ == "__main__":
    main()
