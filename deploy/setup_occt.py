#!/usr/bin/env python3
"""Stage OpenCASCADE 8.0.2 into vendor/: the prebuilt MSVC SDK on Windows, a source build on Linux.

Usage:  python deploy/setup_occt.py [--force] [--jobs N]

Windows: downloads the prebuilt SDK (both archives are checked against pinned SHA-256s in _common.py;
an empty pin or a mismatch stops the run)  (MSVC x64 Release) + 3rdparty runtime DLLs into
vendor/occt/opencascade-8.0.2-vc14-64/ (inc/, win64/vc14/{lib,bin}/, tbb12.dll and the other
64-bit 3rdparty DLLs copied into win64/vc14/bin/). No C++ compilation of OCCT.

Linux: OpenCASCADE publishes no prebuilt Linux SDK, so this downloads the pinned source tarball,
checks its SHA-256 (OCCT_SOURCE_SHA256 in _common.py; an empty pin or a mismatch stops the run),
and builds it with CMake (shared, Release, no Draw / Tcl / Qt / VTK, `$ORIGIN` rpath) into
vendor/occt/opencascade-8.0.2-linux-x64/ (include/opencascade/, lib/). Needs cmake, a C++17
compiler and make (or ninja). Build on an old-glibc system (CI: manylinux_2_28) so the libraries
run on newer distributions.

crates/kernel/build.rs reads either layout (or point OCCT_ROOT at an SDK with the same layout).
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path, PurePosixPath

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import (  # noqa: E402
    IS_LINUX,
    IS_WINDOWS,
    OCCT_BASE,
    OCCT_SOURCE_SHA256,
    OCCT_SOURCE_URL,
    OCCT_3RDPARTY_ZIP_SHA256,
    OCCT_SDK_ZIP_SHA256,
    OCCT_TAG,
    OCCT_VERSION,
    REPO_ROOT,
    default_occt_root,
    download_verified,
    fail,
    log,
    occt_bin_dir,
    run,
    sha256_of,  # noqa: F401  (re-exported)
    verify_sha256,  # noqa: F401  (re-exported)
)

RELEASE_URL = f"https://github.com/Open-Cascade-SAS/OCCT/releases/download/{OCCT_TAG}"
SDK_ZIP = "opencascade-release-no-pch.zip"
THIRDPARTY_ZIP = "3rdparty-vc14-64.zip"

THIRDPARTY_DIR = REPO_ROOT / "vendor" / "3rdparty"


def extract_nested(zip_path: Path, dest: Path) -> None:
    """Extract `zip_path` into `dest`, then extract (and delete) any .zip it contained at top level."""
    with zipfile.ZipFile(zip_path) as zf:
        zf.extractall(dest)
    for inner in list(dest.glob("*.zip")):
        with zipfile.ZipFile(inner) as zf:
            zf.extractall(dest)
        inner.unlink()


def is_release_x64_dll(rel: Path) -> bool:
    """64-bit release DLLs only (judged on the path inside the 3rdparty archive, not the checkout path)."""
    s = rel.as_posix().lower()
    return "64" in s and not re.search(r"debug|x86|32", s)


# ---------------------------------------------------------------------------------------------
# Windows: prebuilt MSVC SDK
# ---------------------------------------------------------------------------------------------


def setup_windows_prebuilt(force: bool) -> None:
    root = default_occt_root(windows=True)
    bin_dir = occt_bin_dir(root, windows=True)
    header = root / "inc" / "Standard_Version.hxx"
    tbb = bin_dir / "tbb12.dll"
    if not force and header.is_file() and tbb.is_file():
        log(f"OpenCASCADE {OCCT_VERSION} SDK + runtime DLLs already present at {root}")
        return

    OCCT_BASE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="occt-") as tmp:
        tmp = Path(tmp)
        if force or not header.is_file():
            z = tmp / SDK_ZIP
            download_verified(f"{RELEASE_URL}/{SDK_ZIP}", z, OCCT_SDK_ZIP_SHA256, "OCCT_SDK_ZIP_SHA256")
            extract_nested(z, OCCT_BASE)
            if not header.is_file():
                fail(f"SDK archive did not contain {header}")

        if force or not tbb.is_file():
            z = tmp / THIRDPARTY_ZIP
            download_verified(f"{RELEASE_URL}/{THIRDPARTY_ZIP}", z, OCCT_3RDPARTY_ZIP_SHA256, "OCCT_3RDPARTY_ZIP_SHA256")
            THIRDPARTY_DIR.mkdir(parents=True, exist_ok=True)
            extract_nested(z, THIRDPARTY_DIR)
            bin_dir.mkdir(parents=True, exist_ok=True)
            copied = 0
            for dll in THIRDPARTY_DIR.rglob("*.dll"):
                if is_release_x64_dll(dll.relative_to(THIRDPARTY_DIR)):
                    shutil.copy2(dll, bin_dir / dll.name)
                    copied += 1
            log(f"Copied {copied} 3rdparty runtime DLLs into {bin_dir}")
            if not tbb.is_file():
                fail(f"tbb12.dll missing from {bin_dir} after unpacking 3rdparty DLLs")

    log(f"OpenCASCADE {OCCT_VERSION} SDK ready at {root}")


# ---------------------------------------------------------------------------------------------
# Linux: source build
# ---------------------------------------------------------------------------------------------


def unsafe_member_reason(member: tarfile.TarInfo) -> str | None:
    """Why `member` must not be extracted (escapes the target dir, device node, ...), else None."""
    name = PurePosixPath(member.name)
    if name.is_absolute() or ".." in name.parts:
        return "path escapes the extraction dir"
    if member.issym() or member.islnk():
        link = PurePosixPath(member.linkname)
        if link.is_absolute():
            return "absolute link target"
        base = name.parent if member.issym() else PurePosixPath()
        depth = 0
        for part in (base / link).parts:
            depth += -1 if part == ".." else (0 if part == "." else 1)
            if depth < 0:
                return "link target escapes the extraction dir"
    elif not (member.isfile() or member.isdir()):
        return "special file"
    return None


def safe_extract_tar(archive: Path, dest: Path) -> None:
    """Extract `archive` into `dest`, refusing any member that could write outside it."""
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive) as tf:
        members = tf.getmembers()
        for m in members:
            reason = unsafe_member_reason(m)
            if reason:
                fail(f"refusing to extract {archive.name}: {m.name!r} ({reason})")
        if hasattr(tarfile, "data_filter"):
            tf.extractall(dest, members=members, filter="data")
        else:
            tf.extractall(dest, members=members)


def find_source_root(extracted: Path) -> Path:
    """The single top-level directory of the source tarball that holds CMakeLists.txt."""
    candidates = [d for d in extracted.iterdir() if d.is_dir() and (d / "CMakeLists.txt").is_file()]
    if len(candidates) != 1:
        fail(f"expected one OCCT source dir with CMakeLists.txt in {extracted}, found {len(candidates)}")
    return candidates[0]


def cmake_configure_args(src: Path, build: Path, install: Path) -> list[str]:
    """CMake configure command for a shared Release OCCT with only the modules inventia-kernel
    links (no Draw test harness, no Tcl/Tk, Qt, VTK, FFmpeg, TBB, OpenGL or X11), installed in
    the Unix layout `include/opencascade` + `lib` with a `$ORIGIN` rpath so the bundled libraries
    find each other wherever they are copied."""
    return [
        "cmake",
        "-S", str(src),
        "-B", str(build),
        "-DCMAKE_BUILD_TYPE=Release",
        f"-DCMAKE_INSTALL_PREFIX={install}",
        f"-DINSTALL_DIR={install}",
        "-DINSTALL_DIR_LAYOUT=Unix",
        "-DINSTALL_DIR_LIB=lib",
        "-DINSTALL_DIR_INCLUDE=include/opencascade",
        "-DBUILD_LIBRARY_TYPE=Shared",
        "-DBUILD_MODULE_Draw=OFF",
        "-DBUILD_DOC_Overview=OFF",
        "-DUSE_TK=OFF",
        "-DUSE_FREETYPE=OFF",
        "-DUSE_FREEIMAGE=OFF",
        "-DUSE_FFMPEG=OFF",
        "-DUSE_OPENVR=OFF",
        "-DUSE_RAPIDJSON=OFF",
        "-DUSE_DRACO=OFF",
        "-DUSE_TBB=OFF",
        "-DUSE_VTK=OFF",
        "-DUSE_OPENGL=OFF",
        "-DUSE_GLES2=OFF",
        "-DUSE_XLIB=OFF",
        "-DCMAKE_INSTALL_RPATH=$ORIGIN",
        "-DCMAKE_BUILD_RPATH_USE_ORIGIN=ON",
    ]


def linux_sdk_ready(root: Path) -> bool:
    """`build.rs` needs the header and the toolkit libraries."""
    return (root / "include" / "opencascade" / "Standard_Version.hxx").is_file() and (
        root / "lib" / "libTKernel.so"
    ).is_file()


def setup_linux_from_source(force: bool, jobs: int) -> None:
    root = default_occt_root(windows=False)
    if not force and linux_sdk_ready(root):
        log(f"OpenCASCADE {OCCT_VERSION} (built from source) already present at {root}")
        return
    if shutil.which("cmake") is None:
        fail("cmake not found on PATH (needed to build OpenCASCADE from source)")

    OCCT_BASE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="occt-src-", dir=OCCT_BASE) as tmp:
        tmp = Path(tmp)
        tarball = tmp / f"occt-{OCCT_VERSION}.tar.gz"
        download_verified(OCCT_SOURCE_URL, tarball, OCCT_SOURCE_SHA256, "OCCT_SOURCE_SHA256")
        safe_extract_tar(tarball, tmp / "src")
        src = find_source_root(tmp / "src")
        build = tmp / "build"
        if root.exists():
            shutil.rmtree(root)
        log(f"Building OpenCASCADE {OCCT_VERSION} from source with {jobs} jobs (this takes a while)...")
        run(cmake_configure_args(src, build, root))
        run(["cmake", "--build", str(build), "--parallel", str(jobs)])
        run(["cmake", "--install", str(build)])

    if not linux_sdk_ready(root):
        fail(f"OCCT install at {root} lacks include/opencascade/Standard_Version.hxx or lib/libTKernel.so")
    log(f"OpenCASCADE {OCCT_VERSION} SDK ready at {root}")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--force", action="store_true", help="download / build again even if the SDK is present")
    ap.add_argument("--jobs", type=int, default=os.cpu_count() or 2, help="parallel build jobs (Linux source build)")
    args = ap.parse_args()

    if IS_WINDOWS:
        setup_windows_prebuilt(args.force)
    elif IS_LINUX:
        setup_linux_from_source(args.force, max(1, args.jobs))
    else:
        fail(f"OpenCASCADE {OCCT_VERSION} staging supports Windows (prebuilt SDK) and Linux (source build) only.")


if __name__ == "__main__":
    main()
