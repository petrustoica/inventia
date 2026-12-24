#!/usr/bin/env python3
"""Build the browser client (`apps/web`, package `inventia-web`) as static files.

Usage:  python deploy/build_web.py [--output-dir DIR] [--dev]   (default: dist/web/)

Steps: `cargo build --target wasm32-unknown-unknown -p inventia-web --release` (no OCCT needed),
then `wasm-bindgen --target web` into DIR, plus `apps/web/index.html` and the favicon. Output:
DIR/index.html, DIR/inventia_web.js, DIR/inventia_web_bg.wasm, DIR/favicon.ico - serve DIR with any
static web server (see apps/web/README.md; the page's origin must be in the gateway's
`[gateway] allowed_origins`).

Needs the `wasm32-unknown-unknown` Rust target (`rustup target add wasm32-unknown-unknown`) and
`wasm-bindgen-cli` of exactly the `wasm-bindgen` version in Cargo.lock; when it is missing or
another version, it is installed with `cargo install --locked wasm-bindgen-cli --version <v>`.
Honours CARGO_TARGET_DIR.
"""

from __future__ import annotations

import argparse
import re
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from _common import REPO_ROOT, fail, fresh_dir, log, run, size_mb, target_dir  # noqa: E402

WASM_TARGET = "wasm32-unknown-unknown"
PACKAGE = "inventia-web"
WASM_NAME = "inventia_web"
WEB_DIR = REPO_ROOT / "apps" / "web"


def locked_version(lock_text: str, crate: str) -> str | None:
    """Version of `crate` in a Cargo.lock text (first entry)."""
    m = re.search(r'\[\[package\]\]\s*name = "' + re.escape(crate) + r'"\s*version = "([^"]+)"', lock_text)
    return m.group(1) if m else None


def installed_wasm_bindgen() -> str | None:
    """`wasm-bindgen --version` -> "0.2.x", or None when the CLI is not on PATH."""
    try:
        out = subprocess.run(["wasm-bindgen", "--version"], capture_output=True, text=True, check=True).stdout
    except (FileNotFoundError, subprocess.CalledProcessError):
        return None
    m = re.search(r"(\d+\.\d+\.\d+)", out)
    return m.group(1) if m else None


def ensure_wasm_bindgen(version: str) -> None:
    have = installed_wasm_bindgen()
    if have == version:
        return
    log(f"wasm-bindgen-cli {version} needed (found {have or 'none'}): cargo install --locked wasm-bindgen-cli --version {version}")
    run(["cargo", "install", "--locked", "wasm-bindgen-cli", "--version", version])
    if installed_wasm_bindgen() != version:
        fail(f"wasm-bindgen {version} is still not on PATH (is ~/.cargo/bin on PATH?)")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--output-dir", type=Path, default=REPO_ROOT / "dist" / "web")
    ap.add_argument("--dev", action="store_true", help="debug build (faster to build, slower to run)")
    args = ap.parse_args()

    version = locked_version((REPO_ROOT / "Cargo.lock").read_text(encoding="utf-8"), "wasm-bindgen")
    if not version:
        fail("wasm-bindgen is not in Cargo.lock (run `cargo check --target wasm32-unknown-unknown -p inventia-web` first)")
    ensure_wasm_bindgen(version)

    profile = "debug" if args.dev else "release"
    cmd = ["cargo", "build", "--target", WASM_TARGET, "-p", PACKAGE]
    if not args.dev:
        cmd.append("--release")
    log(" ".join(cmd))
    run(cmd)
    wasm = target_dir() / WASM_TARGET / profile / f"{WASM_NAME}.wasm"
    if not wasm.is_file():
        fail(f"missing build output {wasm}")

    out = fresh_dir(args.output_dir.resolve())
    log(f"wasm-bindgen --target web -> {out}")
    run(["wasm-bindgen", str(wasm), "--out-dir", str(out), "--out-name", WASM_NAME, "--target", "web", "--no-typescript"])
    shutil.copy2(WEB_DIR / "index.html", out / "index.html")
    icon = REPO_ROOT / "assets" / "inventia.ico"
    if icon.is_file():
        shutil.copy2(icon, out / "favicon.ico")
    for name in ("index.html", f"{WASM_NAME}.js", f"{WASM_NAME}_bg.wasm"):
        if not (out / name).is_file():
            fail(f"missing output {out / name}")
    log(f"Done: {out} ({WASM_NAME}_bg.wasm {size_mb(out / (WASM_NAME + '_bg.wasm'))})")
    log(f"Try it: python -m http.server 8080 --bind 127.0.0.1 --directory \"{out}\"  ->  http://127.0.0.1:8080/")


if __name__ == "__main__":
    main()
