#!/usr/bin/env python3
"""Stage the Linux release tree and package it as a tar.gz and an AppImage.

Usage:  python deploy/package_linux.py [--output-dir DIR] [--download-appimagetool]

Output in DIR (default dist/):
  Inventia.AppDir/                     staged tree (AppRun, inventia.desktop, icon, usr/bin/{binaries, libTK*.so*})
  Inventia-Portable-linux-x64.tar.gz   the same tree under inventia-linux-x64/ (run ./AppRun)
  Inventia-x86_64.AppImage             one file for any glibc distribution (Debian/Ubuntu, Fedora, Arch, ...);
                                       needs `appimagetool` ($APPIMAGETOOL, PATH, or --download-appimagetool,
                                       which fetches the version pinned here and checks its SHA-256). Without
                                       it only the tar.gz is built, with a warning.

The binaries carry an `$ORIGIN` rpath (apps/server/build.rs), so the OpenCASCADE libraries sit next to
them in usr/bin; AppRun also exports LD_LIBRARY_PATH for the server the client spawns. Build on an
old-glibc system (CI: manylinux_2_28) so the package runs on newer distributions.
The same staged tree can later feed .deb / .rpm / AUR packages.
"""

from __future__ import annotations

import argparse
import os
import shutil
import sys
import tarfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import (  # noqa: E402
    BINARIES,
    REPO_ROOT,
    cargo_build_release,
    download_verified,
    fail,
    fresh_dir,
    is_runtime_library,
    log,
    occt_bin_dir,
    occt_root,
    run,
    size_mb,
    stage_documents,
    workspace_version,
)

APP_NAME = "Inventia CAD"
APP_ID = "inventia"
ICON_SVG = REPO_ROOT / "assets" / "inventia-minimal.svg"
APPDIR_NAME = "Inventia.AppDir"
TARBALL_NAME = "Inventia-Portable-linux-x64.tar.gz"
TARBALL_ROOT = "inventia-linux-x64"
APPIMAGE_NAME = "Inventia-x86_64.AppImage"

# Pinned appimagetool, downloaded only with --download-appimagetool (CI).
# SHA-256 is the digest GitHub publishes for the 1.9.1 asset (1.9.0 has none). A mismatch:
# the download is deleted and the run stops (fail closed).
APPIMAGETOOL_VERSION = "1.9.1"
APPIMAGETOOL_URL = (
    f"https://github.com/AppImage/appimagetool/releases/download/{APPIMAGETOOL_VERSION}/appimagetool-x86_64.AppImage"
)
APPIMAGETOOL_SHA256 = "ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"


def render_desktop() -> str:
    """Freedesktop desktop entry; `Exec` is the bare binary name (resolved by the AppImage runtime / PATH)."""
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        f"Name={APP_NAME}\n"
        "Comment=Real-time parametric 3D CAD and assembly\n"
        "Exec=inventia-client\n"
        f"Icon={APP_ID}\n"
        "Terminal=false\n"
        "Categories=Graphics;Engineering;\n"
        f"X-AppImage-Version={workspace_version()}\n"
    )


def render_apprun() -> str:
    """AppImage entry point (also the launcher inside the tar.gz)."""
    return (
        "#!/bin/sh\n"
        'HERE="$(dirname "$(readlink -f "$0")")"\n'
        'export LD_LIBRARY_PATH="$HERE/usr/bin${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
        'exec "$HERE/usr/bin/inventia-client" "$@"\n'
    )


def copy_keep_links(src: Path, dest_dir: Path) -> None:
    """Copy a file, keeping a symlink (libTKernel.so -> libTKernel.so.8.0) as a symlink."""
    dest = dest_dir / src.name
    if dest.exists() or dest.is_symlink():
        return  # first occurrence of each name wins
    if src.is_symlink():
        os.symlink(os.readlink(src), dest)
    else:
        shutil.copy2(src, dest)


def stage_tree(stage: Path, release: Path, lib_dirs: list, icon: Path = ICON_SVG) -> list:
    """Build the AppDir layout in `stage` (emptied first); returns the staged library names."""
    fresh_dir(stage)
    bindir = stage / "usr" / "bin"
    bindir.mkdir(parents=True)
    for b in BINARIES:
        src = release / b
        if not src.is_file():
            fail(f"missing build output {src}")
        shutil.copy2(src, bindir)
        (bindir / b).chmod(0o755)
    for d in lib_dirs:
        if d.is_dir():
            for lib in sorted(d.iterdir()):
                if (lib.is_file() or lib.is_symlink()) and is_runtime_library(lib.name):
                    copy_keep_links(lib, bindir)
    libs = sorted(p.name for p in bindir.iterdir() if p.name not in BINARIES)
    if not any(n.startswith("libTKernel.so") for n in libs):
        fail("libTKernel.so was not staged; run deploy/setup_occt.py first (or set OCCT_ROOT)")

    apprun = stage / "AppRun"
    apprun.write_text(render_apprun(), encoding="utf-8", newline="\n")
    apprun.chmod(0o755)
    desktop = render_desktop()
    (stage / f"{APP_ID}.desktop").write_text(desktop, encoding="utf-8", newline="\n")
    apps = stage / "usr" / "share" / "applications"
    apps.mkdir(parents=True)
    (apps / f"{APP_ID}.desktop").write_text(desktop, encoding="utf-8", newline="\n")
    if not icon.is_file():
        fail(f"icon {icon} not found")
    icons = stage / "usr" / "share" / "icons" / "hicolor" / "scalable" / "apps"
    icons.mkdir(parents=True)
    shutil.copy2(icon, icons / f"{APP_ID}.svg")
    shutil.copy2(icon, stage / f"{APP_ID}.svg")
    return libs


def write_tar_gz(stage: Path, dest: Path, root_name: str = TARBALL_ROOT) -> None:
    """tar.gz of the staged tree under `root_name`, keeping modes and symlinks, owner reset."""
    if dest.exists():
        dest.unlink()
    dest.parent.mkdir(parents=True, exist_ok=True)

    def reset_owner(ti: tarfile.TarInfo) -> tarfile.TarInfo:
        ti.uid = ti.gid = 0
        ti.uname = ti.gname = "root"
        return ti

    with tarfile.open(dest, "w:gz", compresslevel=9) as tf:
        tf.add(stage, arcname=root_name, filter=reset_owner)


def appimagetool_command(tool: Path, stage: Path, dest: Path) -> list:
    """`appimagetool <AppDir> <out>`; an AppImage-packaged tool runs extracted so it needs no FUSE."""
    cmd = [str(tool)]
    if tool.name.endswith(".AppImage"):
        cmd.append("--appimage-extract-and-run")
    return cmd + [str(stage), str(dest)]


def find_appimagetool():
    env = os.environ.get("APPIMAGETOOL")
    if env and Path(env).is_file():
        return Path(env)
    found = shutil.which("appimagetool")
    return Path(found) if found else None


def download_appimagetool(into: Path) -> Path:
    into.mkdir(parents=True, exist_ok=True)
    tool = into / "appimagetool-x86_64.AppImage"
    download_verified(APPIMAGETOOL_URL, tool, APPIMAGETOOL_SHA256, "APPIMAGETOOL_SHA256")
    tool.chmod(0o755)
    return tool


def release_artifacts(dist: Path) -> dict:
    return {"tarball": dist / TARBALL_NAME, "appimage": dist / APPIMAGE_NAME}


def package(dist: Path, release: Path, fetch_tool: bool) -> None:
    """Stage, write the tar.gz and, when appimagetool is available, the AppImage."""
    stage = dist / APPDIR_NAME
    lib_dirs = [release, occt_bin_dir(occt_root()), *sorted((release / "build").glob("inventia-kernel-*/out/occt_bin"))]
    libs = stage_tree(stage, release, lib_dirs)
    stage_documents(stage)
    log(f"Staged {len(libs)} runtime libraries.")
    arts = release_artifacts(dist)
    write_tar_gz(stage, arts["tarball"])
    log(f"Created {arts['tarball'].name} ({size_mb(arts['tarball'])})")

    tool = find_appimagetool()
    if tool is None and fetch_tool:
        tool = download_appimagetool(dist / "tools")
    if tool is None:
        log("WARNING: appimagetool not found ($APPIMAGETOOL / PATH / --download-appimagetool); no AppImage built (tar.gz only).")
        return
    appimage = arts["appimage"]
    if appimage.exists():
        appimage.unlink()
    run(appimagetool_command(tool, stage, appimage), env={**os.environ, "ARCH": "x86_64"})
    if not appimage.is_file():
        fail(f"appimagetool finished but {appimage} was not created")
    log(f"Created {appimage.name} ({size_mb(appimage)})")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--output-dir", type=Path, default=REPO_ROOT / "dist")
    ap.add_argument("--download-appimagetool", action="store_true", help="fetch the pinned appimagetool (SHA-256 checked)")
    args = ap.parse_args()
    if sys.platform != "linux":
        fail("package_linux.py builds the Linux package and must run on Linux")
    package(args.output_dir.resolve(), cargo_build_release(), args.download_appimagetool)


if __name__ == "__main__":
    main()
