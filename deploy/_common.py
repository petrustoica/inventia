"""Shared helpers for the build / packaging scripts (standard library only, Python 3.9+)."""

from __future__ import annotations

import hashlib
import json
import os
import platform
import re
import shutil
import struct
import subprocess
import sys
import urllib.request
import zipfile
from pathlib import Path
from typing import NoReturn

REPO_ROOT = Path(__file__).resolve().parent.parent
OCCT_VERSION = "8.0.2"
# Git tag of that release (OCCT tags use underscores: V8_0_2).
OCCT_TAG = "V" + OCCT_VERSION.replace(".", "_")
IS_WINDOWS = platform.system() == "Windows"
IS_LINUX = platform.system() == "Linux"
OCCT_BASE = REPO_ROOT / "vendor" / "occt"

# OCCT source release built on Linux by `setup_occt.py` (no prebuilt Linux SDK is published).
OCCT_SOURCE_URL = f"https://github.com/Open-Cascade-SAS/OCCT/archive/refs/tags/{OCCT_TAG}.tar.gz"
# SHA-256 of OCCT_SOURCE_URL (GitHub does not publish digests for tag archives: hash the downloaded
# file). A mismatch stops setup_occt.py (fail closed).
OCCT_SOURCE_SHA256 = "4b3ecaa559cd4f772a8a763668ca692bf79a36b05c41e8871139eb8d4625de9c"

# The Windows prebuilt SDK archives that `setup_occt.py` downloads from the OCCT release.
# SHA-256 digests published by GitHub for the OCCT_TAG release assets
# (opencascade-release-no-pch.zip, 3rdparty-vc14-64.zip). A mismatch stops the run (fail closed).
OCCT_SDK_ZIP_SHA256 = "1c9ea17bc464b7041db483d4ddec4bd7618d0058381e4d54083b1a9d383d1fd4"
OCCT_3RDPARTY_ZIP_SHA256 = "41e25470eabc3a9768de5c4b9285ddabe7cd89044d933df98575f8f890897e3a"


def default_occt_root(windows: bool = IS_WINDOWS) -> Path:
    """Vendored SDK: the MSVC prebuilt one on Windows, the one built from source elsewhere."""
    name = f"opencascade-{OCCT_VERSION}-vc14-64" if windows else f"opencascade-{OCCT_VERSION}-linux-x64"
    return OCCT_BASE / name


DEFAULT_OCCT_ROOT = default_occt_root()
EXE = ".exe" if IS_WINDOWS else ""
BINARIES = ("inventia-client", "inventia-server")


def log(msg: str) -> None:
    print(f"[inventia] {msg}", flush=True)


def fail(msg: str) -> NoReturn:
    print(f"[inventia] ERROR: {msg}", file=sys.stderr, flush=True)
    sys.exit(1)


def occt_root() -> Path:
    """`OCCT_ROOT` if set (as `crates/kernel/build.rs` reads it), else the vendored SDK."""
    env = os.environ.get("OCCT_ROOT")
    return Path(env).resolve() if env else DEFAULT_OCCT_ROOT


def occt_bin_dir(root: Path | None = None, windows: bool = IS_WINDOWS) -> Path:
    """OCCT runtime libraries: `win64/vc14/bin` (DLLs) on Windows, `lib` (`libTK*.so*`) on Linux."""
    root = root or occt_root()
    return root / "win64" / "vc14" / "bin" if windows else root / "lib"


def target_dir() -> Path:
    """Cargo's target dir (honours `CARGO_TARGET_DIR`)."""
    env = os.environ.get("CARGO_TARGET_DIR")
    return Path(env).resolve() if env else REPO_ROOT / "target"


def cargo_build_release() -> Path:
    """`cargo build --release --workspace`; returns the release output dir. Fails loudly."""
    log("Building release binaries (cargo build --release --workspace)...")
    run(["cargo", "build", "--release", "--workspace"])
    out = target_dir() / "release"
    for name in BINARIES:
        if not (out / f"{name}{EXE}").is_file():
            fail(f"missing build output {out / (name + EXE)}")
    return out


def run(cmd: list[str], **kwargs) -> None:
    try:
        subprocess.run(cmd, cwd=kwargs.pop("cwd", REPO_ROOT), check=True, **kwargs)
    except FileNotFoundError:
        fail(f"'{cmd[0]}' not found on PATH")
    except subprocess.CalledProcessError as e:
        fail(f"{' '.join(cmd)} failed with exit code {e.returncode}")


def workspace_version() -> str:
    """`[workspace.package] version` (or the first `version = "..."`) in the root Cargo.toml."""
    text = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'^\s*version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not m:
        fail("no version found in Cargo.toml")
    return m.group(1)


WINDOWS_NOTICES = """
FFmpeg 3.3.4 (avcodec-57, avformat-57, avutil-55, swscale-4): LGPL 2.1 or later (its text
  is in this file). Source: https://ffmpeg.org/releases/
OpenVR 1.14.15 (openvr_api): BSD 3-Clause, Copyright (c) Valve Corporation.
  https://github.com/ValveSoftware/openvr/blob/v1.14.15/LICENSE
jemalloc: BSD 2-Clause, Copyright (C) Jason Evans, Mozilla Foundation, Facebook, Inc.
  https://github.com/jemalloc/jemalloc/blob/dev/COPYING
Microsoft Visual C++ runtime (msvcp140*, vcruntime140*, vcomp140) and d3dcompiler_47: redistributed
  under the Visual Studio and Windows SDK license terms.
All of them come unchanged with the OpenCASCADE SDK or Visual Studio.
"""


def third_party_licenses() -> str:
    """License texts of everything a release package bundles: the native libraries under vendor/
    and every crate in Cargo.lock (more than one platform uses, never less)."""
    parts: list[tuple[str, Path]] = []
    root = occt_root()
    names = ("licen", "copying", "copyright", "notice", "unlicense", "occt_lgpl_exception")

    def is_license(p: Path) -> bool:
        return p.is_file() and p.name.lower().lstrip(".").startswith(names) and p.suffix.lower() not in (".rs", ".html", ".py")

    natives = [root, root / "share" / "doc" / "opencascade"]
    third = REPO_ROOT / "vendor" / "3rdparty"
    if IS_WINDOWS and third.is_dir():
        natives += sorted(p for p in third.glob("*/*") if p.is_dir() and not p.name.startswith(("qt", "vtk", "doxygen")))
        natives += sorted(p.parent for p in third.glob("*/tcltk*/lib/tk8.6/license.terms"))
    for d in natives:
        if d.is_dir():
            parts += [(d.name, f) for f in sorted(d.iterdir()) if is_license(f)]
    if not parts:
        fail(f"no OpenCASCADE license found in {root}")
    meta = subprocess.run(["cargo", "metadata", "--format-version", "1", "--locked"], cwd=REPO_ROOT, capture_output=True, check=True)
    texts: dict[str, list[str]] = {}
    for label, f in parts:
        texts.setdefault(f.read_text(encoding="utf-8", errors="replace").strip(), []).append(label)
    for pkg in json.loads(meta.stdout.decode("utf-8"))["packages"]:
        if pkg["source"] is None:
            continue  # a workspace crate
        label = f"{pkg['name']} {pkg['version']} ({pkg['license'] or 'see text'})"
        found = [f for f in sorted(Path(pkg["manifest_path"]).parent.iterdir()) if is_license(f)]
        for f in found:
            texts.setdefault(f.read_text(encoding="utf-8", errors="replace").strip(), []).append(label)
        if not found:
            texts.setdefault(f"(no license file in the package; license: {pkg['license']}, {pkg['repository']})", []).append(label)
    if IS_WINDOWS:
        texts[WINDOWS_NOTICES.strip()] = ["Windows libraries whose SDK carries no license file"]
    rule = "=" * 80
    return "\n".join(f"{rule}\n{', '.join(dict.fromkeys(labels))}\n{rule}\n\n{text}\n" for text, labels in texts.items())


def pe_imports(path: Path) -> list[str]:
    """Lower-case names of the DLLs a Windows executable or DLL imports (delay-loaded ones too)."""
    d = path.read_bytes()
    pe = struct.unpack_from("<I", d, 0x3C)[0]
    if d[pe:pe + 4] != b"PE\0\0":
        fail(f"{path} is not a Windows executable")
    n_sections, opt_size = struct.unpack_from("<H", d, pe + 6)[0], struct.unpack_from("<H", d, pe + 20)[0]
    opt = pe + 24
    directories = opt + (112 if struct.unpack_from("<H", d, opt)[0] == 0x20B else 96)
    sections = [struct.unpack_from("<IIII", d, opt + opt_size + 40 * i + 8) for i in range(n_sections)]

    def offset(rva: int) -> int:
        return next(rva - va + raw for vsize, va, rsize, raw in sections if va <= rva < va + max(vsize, rsize))

    out = []
    for index, entry_size, name_at in ((1, 20, 12), (13, 32, 4)):  # import and delay-import tables
        rva = struct.unpack_from("<I", d, directories + 8 * index)[0]
        if not rva:
            continue
        entry = offset(rva)
        while name := struct.unpack_from("<I", d, entry + name_at)[0]:
            start = offset(name)
            out.append(d[start:d.index(b"\0", start)].decode("ascii").lower())
            entry += entry_size
    return out


def needed_libraries(programs: list[Path], available: dict[str, Path], extra: tuple[str, ...] = ()) -> set[str]:
    """Names in `available` (lower-case name -> file) that `programs` load, directly or through
    another library, plus `extra` (libraries loaded by name at run time)."""
    needed: set[str] = set()
    todo = list(programs) + [available[n] for n in extra if n in available]
    needed.update(n for n in extra if n in available)
    while todo:
        for name in pe_imports(todo.pop()):
            if name in available and name not in needed:
                needed.add(name)
                todo.append(available[name])
    return needed


def stage_documents(stage: Path) -> None:
    """README, the AGPL text and the third-party license texts, into a package's top folder."""
    for doc in ("README.md", "LICENSE"):
        shutil.copy2(REPO_ROOT / doc, stage)
    (stage / "THIRD_PARTY_LICENSES.txt").write_text(third_party_licenses(), encoding="utf-8", newline="\n")


def is_runtime_library(name: str) -> bool:
    """Shared libraries that ship next to the executables (no debug, Qt5 or VTK modules)."""
    lower = name.lower()
    if not (lower.endswith((".dll", ".so", ".dylib")) or ".so." in lower):
        return False
    if lower.startswith("tk") or name.startswith("libTK"):
        return True  # every OpenCASCADE toolkit
    stem = lower[3:] if lower.startswith("lib") else lower  # libQt5Core.so.5 -> qt5core.so.5
    return not ("_debug" in lower or stem.startswith(("qt5", "vtk")) or re.match(r"q[a-z]", stem))


def fresh_dir(path: Path) -> Path:
    if path.exists():
        shutil.rmtree(path)
    path.mkdir(parents=True)
    return path


def zip_dir(src: Path, dest: Path, root_name: str | None = None) -> None:
    """Zip the contents of `src` into `dest` (inside folder `root_name` when given)."""
    if dest.exists():
        dest.unlink()
    dest.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(dest, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for f in sorted(src.rglob("*")):
            if f.is_file():
                rel = f.relative_to(src)
                zf.write(f, str(Path(root_name) / rel) if root_name else str(rel))


def size_mb(path: Path) -> str:
    return f"{path.stat().st_size / (1024 * 1024):.2f} MB"


def download(url: str, dest: Path) -> None:
    log(f"Downloading {url} ...")
    with urllib.request.urlopen(url) as resp, open(dest, "wb") as out:
        shutil.copyfileobj(resp, out)


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def verify_sha256(path: Path, expected: str, pin_name: str = "OCCT_SOURCE_SHA256") -> None:
    """Fail closed: an empty or malformed pin or a mismatch deletes `path` and exits non-zero."""
    actual = sha256_of(path)
    pin = expected.strip().lower()
    if not pin:
        path.unlink(missing_ok=True)
        fail(
            f"no SHA-256 pinned for {path.name} ({pin_name} in deploy/_common.py is empty). "
            f"The downloaded file hashes to {actual}: verify that against an official source, "
            "pin it in deploy/_common.py, and run again."
        )
    if not re.fullmatch(r"[0-9a-f]{64}", pin):
        path.unlink(missing_ok=True)
        fail(f"{pin_name} is not a 64-digit hex SHA-256: {expected!r}")
    if actual != pin:
        path.unlink(missing_ok=True)
        fail(f"SHA-256 mismatch for {path.name}: expected {pin}, got {actual}; file deleted")
    log(f"SHA-256 verified for {path.name}")


def download_verified(url: str, dest: Path, expected_sha256: str, pin_name: str) -> None:
    """Download `url` to `dest` and check it against the pinned hash (the file is deleted on failure)."""
    download(url, dest)
    verify_sha256(dest, expected_sha256, pin_name)
