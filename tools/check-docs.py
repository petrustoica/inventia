#!/usr/bin/env python3
"""Check that the paths, crate names and code identifiers that docs mention exist in the repo.

Usage:  python tools/check-docs.py [--output FILE]
Exit:   0 when nothing is reported, 1 otherwise.

Scanned docs: AGENTS.md, every Markdown file under docs/ and .agents/skills/, and every tracked README.md.
Fenced code blocks are skipped.

Checked in each doc line:
  - Markdown link targets (relative): must exist relative to the doc.
  - Backtick spans:
      path        has a '/' or a known file extension -> must exist relative to the repo root,
                  the doc's folder, the doc's crate root or that crate's src/, or as a suffix of
                  a tracked path. A bare file name may be any tracked file. A path or file name
                  that appears verbatim in tracked source text (a runtime file such as
                  `hub.sqlite3`, an SDK path such as `win64/vc14/bin`) also counts.
      crate       inventia-* / inventia_* -> must be a workspace package (or a source word).
      identifier  code-like piece (has '::', '_', CamelCase, or ends in '()') -> every segment
                  must appear as a word in tracked source (.rs .wgsl .py .cpp .h .toml .yml .json)
                  or as a package name in Cargo.lock. `a::{b, c}` and `x_{y,z}` are expanded.
    Plain lowercase words, numbers, unit words (GiB, MPa), unit ratios (g/cm3), shell commands,
    globs (*), placeholders (<x>) and generated / ignored locations (target/, vendor/, dist/,
    $OUT_DIR, %APPDATA%) are not checked.
Standard library only; the tree is `git ls-files` plus untracked, non-ignored files. Runs in well under a second.
"""
from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path, PurePosixPath

ROOT = Path(__file__).resolve().parent.parent
SOURCE_EXTS = {".rs", ".wgsl", ".py", ".cpp", ".h", ".toml", ".yml", ".yaml", ".json"}
FILE_EXTS = SOURCE_EXTS | {".md", ".lock", ".svg", ".ico", ".txt", ".nsi", ".exe", ".dll", ".lib",
                           ".sqlite3", ".hxx", ".step", ".dxf", ".pdf", ".zip"}
SKIP_PATH_PREFIXES = ("target/", "vendor/", "dist/", "$", "%", "~", "/", "http", "inventia://", "C:", "<", "...")
UNITS = {"GiB", "MiB", "KiB", "GHz", "MHz", "kHz", "MPa", "GPa", "kPa"}
WORD = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
IDENT_PIECE = re.compile(
    r"(?<![\w*{,])\.?[A-Za-z_][A-Za-z0-9_]*(?:\{[^{}]*\}[A-Za-z0-9_]*)?"
    r"(?:::[A-Za-z_{][A-Za-z0-9_,{} ]*)*(?:\(\))?")
CRATE = re.compile(r"\binventia[-_][a-z][a-z0-9_-]*[a-z0-9]")
LINK = re.compile(r"\]\(([^)\s]+)\)")
BACKTICK = re.compile(r"`([^`\n]+)`")


def git_files() -> list[str]:
    out = subprocess.run(["git", "ls-files", "--cached", "--others", "--exclude-standard"], cwd=ROOT, capture_output=True, text=True, check=True)
    return [f for f in out.stdout.splitlines() if (ROOT / f).exists()]


def expand_braces(token: str) -> list[str]:
    m = re.search(r"\{([^{}]*)\}", token)
    if not m:
        return [token]
    out: list[str] = []
    for part in m.group(1).split(","):
        out.extend(expand_braces(token[: m.start()] + part.strip() + token[m.end():]))
    return out


def normalize(p: str) -> str:
    parts: list[str] = []
    for seg in p.split("/"):
        if seg in ("", "."):
            continue
        if seg == "..":
            if parts:
                parts.pop()
            continue
        parts.append(seg)
    return "/".join(parts)


class Repo:
    def __init__(self) -> None:
        self.files = git_files()
        self.file_set = set(self.files)
        self.dirs: set[str] = set()
        for f in self.files:
            p = PurePosixPath(f).parent
            while str(p) not in (".", ""):
                self.dirs.add(str(p))
                p = p.parent
        self.basenames = {PurePosixPath(f).name for f in self.files}
        self.words: set[str] = set()
        self.crates: set[str] = set()
        self.crate_roots: list[str] = []
        texts: list[str] = []
        for f in self.files:
            path = PurePosixPath(f)
            if path.suffix in SOURCE_EXTS:
                text = (ROOT / f).read_text(encoding="utf-8", errors="replace")
                texts.append(text)
                self.words.update(WORD.findall(text))
            if path.name == "Cargo.toml" and str(path.parent) != ".":
                m = re.search(r'^name\s*=\s*"([^"]+)"', (ROOT / f).read_text(encoding="utf-8"), re.M)
                if m:
                    self.crates.update({m.group(1), m.group(1).replace("-", "_")})
                    self.crate_roots.append(str(path.parent))
        self.source_text = "\n".join(texts)
        self.crate_roots.sort(key=len, reverse=True)
        lock = ROOT / "Cargo.lock"
        if lock.exists():
            for name in re.findall(r'^name = "([^"]+)"', lock.read_text(encoding="utf-8"), re.M):
                self.words.update({name, name.replace("-", "_")})

    def crate_root_of(self, doc: str) -> str | None:
        return next((r for r in self.crate_roots if doc.startswith(r + "/")), None)

    def path_exists(self, rel: str, doc: str) -> bool:
        rel = rel.rstrip("/")
        if not rel or rel == ".":
            return True
        bases = ["", str(PurePosixPath(doc).parent)]
        crate = self.crate_root_of(doc)
        if crate:
            bases += [crate, crate + "/src"]
        for base in bases:
            cand = normalize(f"{base}/{rel}" if base not in ("", ".") else rel)
            if cand in self.file_set or cand in self.dirs:
                return True
        if "/" not in rel:
            return rel in self.basenames or rel in self.source_text
        if any(f.endswith("/" + rel) for f in self.files) or any(d.endswith("/" + rel) for d in self.dirs):
            return True
        if rel in self.source_text:
            return True
        # An external (SDK / runtime) path the code builds by joining quoted segments, e.g.
        # occt_root.join("win64").join("vc14").join("lib"). Only for paths outside the repo tree.
        segs = rel.split("/")
        return segs[0] not in self.dirs and all(f'"{s}"' in self.source_text for s in segs)


def looks_like_path(tok: str) -> bool:
    if " " in tok or tok.startswith(("-", "#", "@")) or "::" in tok:
        return False
    if "/" in tok:
        if tok.startswith("//") or not re.fullmatch(r"[\w.\-/{},*<>$%:]+", tok):
            return False
        segs = [s for s in tok.split("/") if s and s != "..."]
        has_ext = any(PurePosixPath(s).suffix in FILE_EXTS for s in segs)
        if not has_ext and not tok.endswith("/") and all(len(s) <= 3 for s in segs):
            return False  # unit ratio such as `g/cm3`, `A/3`
        if not has_ext and any("." in s for s in segs):
            return False  # alternatives such as `Body.set_name/set_material`
        return True
    return PurePosixPath(tok).suffix in FILE_EXTS and re.fullmatch(r"[\w.\-{},]+", tok) is not None


def code_like(piece: str) -> bool:
    core = piece.lstrip(".").removesuffix("()")
    if len(core) < 3 or core in UNITS:
        return False
    return ("::" in core or "_" in core.strip("_") or piece.endswith("()")
            or re.search(r"[a-z][A-Z]", core) is not None
            or re.fullmatch(r"[A-Z][a-z0-9]+[A-Z]\w*", core) is not None)


def check_token(repo: Repo, tok: str, doc: str) -> list[tuple[str, str]]:
    tok = re.sub(r":\d[\d\-, ]*$", "", tok.strip()).rstrip(".,;")
    if not tok or tok.startswith(("http", "cargo ", "python ", "git ", "$ ", "--")):
        return []
    problems: list[tuple[str, str]] = []
    if looks_like_path(tok):
        if tok.startswith(SKIP_PATH_PREFIXES) or any(c in tok for c in "*<$"):
            return []
        for cand in expand_braces(tok):
            if not repo.path_exists(cand, doc):
                problems.append(("path", cand))
        return problems
    for m in CRATE.finditer(tok):
        if tok[m.end(): m.end() + 1] == "/":
            continue
        name = m.group(0)
        if name not in repo.crates and name not in repo.words and name not in repo.source_text:
            problems.append(("crate", name))
    rest = CRATE.sub(" ", tok)
    rest = re.sub(r'"[^"]*"|\'[^\']*\'', " ", rest).replace("/", " ")
    for m in IDENT_PIECE.finditer(rest):
        piece = m.group(0)
        if not code_like(piece):
            continue
        for variant in expand_braces(piece):
            segs = [s.strip() for s in re.split(r"::|\.", variant.removesuffix("()"))]
            if any(s and WORD.fullmatch(s) and s not in repo.words for s in segs):
                problems.append(("identifier", variant.strip()))
                break
    return problems


def doc_list(repo: Repo) -> list[str]:
    docs = [f for f in repo.files if f.endswith(".md") and (
        f == "AGENTS.md" or f.startswith(("docs/", ".agents/skills/")) or PurePosixPath(f).name == "README.md")]
    return sorted(d for d in docs)


def main() -> int:
    ap = argparse.ArgumentParser(description="Report doc references that do not exist in the repo.")
    ap.add_argument("--output", help="also write the report to this file")
    args = ap.parse_args()
    repo = Repo()
    docs = doc_list(repo)
    lines: list[str] = []
    for doc in docs:
        in_fence = False
        for no, line in enumerate((ROOT / doc).read_text(encoding="utf-8").splitlines(), 1):
            if line.lstrip().startswith("```"):
                in_fence = not in_fence
                continue
            if in_fence:
                continue
            found: set[tuple[str, str]] = set()
            for m in LINK.finditer(line):
                target = m.group(1).split("#")[0]
                if target and not re.match(r"^[a-z]+:", target):
                    full = normalize(f"{PurePosixPath(doc).parent}/{target}")
                    if full not in repo.file_set and full not in repo.dirs:
                        found.add(("link", target))
            for m in BACKTICK.finditer(line):
                found.update(check_token(repo, m.group(1), doc))
            lines.extend(f"{doc}:{no}: {kind}: {tok}" for kind, tok in sorted(found))
    out = "\n".join(lines + [f"check-docs: {len(lines)} unresolved reference(s) in {len(docs)} docs"])
    print(out)
    if args.output:
        Path(args.output).write_text(out + "\n", encoding="utf-8")
    return 1 if lines else 0


if __name__ == "__main__":
    sys.exit(main())
