#!/usr/bin/env python3
"""Build release binaries, stage them with their runtime libraries, and create the release assets.

Usage:  python deploy/build_installer.py [--version X.Y.Z] [--output-dir DIR] [--write-nsi-only]   (default: dist/)

Output in DIR (Linux: tar.gz + AppImage + version.json, see package_linux.py):
  inventia-win64/               staged app (executables, README.md, USAGE.md if present, runtime libs)
  Inventia-Portable-win64.zip   the staged folder zipped
  version.json                  release manifest (version, UTC date, download URLs)
  Inventia-Setup-x64.exe        NSIS per-user installer (Windows, needs makensis.exe on PATH or in the
                                Program Files NSIS folders; skipped with a warning when absent)

Version: --version, else GITHUB_REF_NAME when it looks like vX.Y.Z, else Cargo.toml's version.
Used by .github/workflows/release.yml on v* tags and workflow_dispatch.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_linux  # noqa: E402
from _common import (  # noqa: E402
    BINARIES,
    EXE,
    IS_LINUX,
    IS_WINDOWS,
    REPO_ROOT,
    cargo_build_release,
    fail,
    fresh_dir,
    is_runtime_library,
    log,
    needed_libraries,
    occt_bin_dir,
    occt_root,
    run,
    sha256_of,
    size_mb,
    stage_documents,
    target_dir,
    workspace_version,
    zip_dir,
)

DEFAULT_REPOSITORY = "petrustoica/inventia"
ICON = REPO_ROOT / "assets" / "inventia.ico"

# Closes what runs from $INSTDIR before its files are replaced or removed (the .exe files are
# locked while they run). WMI, because 32-bit PowerShell sees no paths of 64-bit processes; the
# folder goes through an environment variable, so no quoting. First call: exit code 2 (ask) when a window, a
# hosted hub or a server the user started runs (the app's own node is closed without asking).
# Second call: windows are asked to close first; exit code 3 when something still runs.
CLOSE_RUNNING = r"""
!macro PowerShell SCRIPT
  System::Call 'Kernel32::SetEnvironmentVariable(t "INVENTIA_DIR", t "$INSTDIR")i'
  nsExec::Exec `"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -Command "function Running { Get-CimInstance Win32_Process | Where-Object { $$_.Name -like 'inventia-*' -and $$_.ExecutablePath -and $$_.ExecutablePath.StartsWith($$env:INVENTIA_DIR + '\', 5) } }; ${SCRIPT}"`
  Pop $0
!macroend

!macro CloseRunning UN
Function ${UN}CloseRunning
  !insertmacro PowerShell "if (Running | Where-Object { $$_.Name -ne 'inventia-server.exe' -or $$_.CommandLine -like '*--hub*' -or $$_.CommandLine -notlike '*--bind 127.0.0.1:*' }) { exit 2 }"
  StrCmp $0 "2" 0 stop
  MessageBox MB_OKCANCEL|MB_ICONINFORMATION "Inventia is running and will be closed. Finish any open sketch or dialog first; everything else is already saved.$\r$\n$\r$\nIf this computer hosts a server, it stops too: press Start hosting again afterwards." /SD IDOK IDOK stop
  Abort
stop:
  !insertmacro PowerShell "Running | ForEach-Object { $$p = Get-Process -Id $$_.ProcessId -ErrorAction SilentlyContinue; if ($$p) { [void]$$p.CloseMainWindow() } }; for ($$i = 0; $$i -lt 10 -and (Running | Where-Object Name -eq 'inventia-client.exe'); $$i++) { Start-Sleep -Milliseconds 500 }; for ($$i = 0; $$i -lt 10 -and (Running); $$i++) { Running | ForEach-Object { Stop-Process -Id $$_.ProcessId -Force -ErrorAction SilentlyContinue }; Start-Sleep -Milliseconds 300 }; if (Running) { exit 3 }"
  StrCmp $0 "3" 0 done
  MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "Inventia could not be closed. Close it, then press Retry." /SD IDCANCEL IDRETRY stop
  Abort
done:
FunctionEnd
!macroend
"""

NSI_TEMPLATE = r"""Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"

!define APP_NAME "Inventia CAD"
!define APP_VERSION "@VERSION@"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\InventiaCAD"

Name "${APP_NAME}"
OutFile "@OUTFILE@"
InstallDir "$LOCALAPPDATA\Programs\Inventia CAD"
InstallDirRegKey HKCU "Software\InventiaCAD" "InstallDir"
RequestExecutionLevel user
VIProductVersion "@VERSION4@"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION} alpha"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "FileDescription" "${APP_NAME} installer"
VIAddVersionKey "LegalCopyright" "AGPL-3.0-or-later"
SetCompressor /SOLID lzma
ShowInstDetails nevershow
@CLOSE_RUNNING@!insertmacro CloseRunning ""
!insertmacro CloseRunning "un."

!define MUI_ICON "@ICON@"
!define MUI_UNICON "@ICON@"
!define MUI_FINISHPAGE_RUN "$INSTDIR\inventia-client.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch ${APP_NAME}"

!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; "/S /RESTART": how Inventia updates itself.
Function .onInstSuccess
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/RESTART" $R1
  IfErrors +2 0
  Exec '"$INSTDIR\inventia-client.exe"'
FunctionEnd

Section "Inventia CAD (required)" SecMain
  SectionIn RO
  Call CloseRunning
  SetOutPath "$INSTDIR"
  File /r "@STAGE@\*.*"
  File "@ICON@"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  CreateDirectory "$SMPROGRAMS\Inventia CAD"
  CreateShortcut "$SMPROGRAMS\Inventia CAD\Inventia CAD.lnk" "$INSTDIR\inventia-client.exe" "" "$INSTDIR\inventia.ico"
@SERVER_SHORTCUT@  CreateShortcut "$SMPROGRAMS\Inventia CAD\Uninstall Inventia CAD.lnk" "$INSTDIR\Uninstall.exe" "" "$INSTDIR\inventia.ico"
  WriteRegStr HKCU "Software\InventiaCAD" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${APP_NAME} ${APP_VERSION} (alpha)"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "Inventia CAD Project"
  WriteRegStr HKCU "${UNINST_KEY}" "DisplayIcon" "$INSTDIR\inventia.ico"
  WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
SectionEnd

Section /o "Desktop shortcut" SecDesktop
  CreateShortcut "$DESKTOP\Inventia CAD.lnk" "$INSTDIR\inventia-client.exe" "" "$INSTDIR\inventia.ico"
SectionEnd

Section "Uninstall"
  Call un.CloseRunning
  Delete "$DESKTOP\Inventia CAD.lnk"
  RMDir /r "$SMPROGRAMS\Inventia CAD"
  RMDir /r "$INSTDIR"
  DeleteRegKey HKCU "${UNINST_KEY}"
  DeleteRegKey HKCU "Software\InventiaCAD"
SectionEnd
"""

SERVER_SHORTCUT_LINE = (
    r'  CreateShortcut "$SMPROGRAMS\Inventia CAD\Inventia Server.lnk" '
    r'"$INSTDIR\inventia-server.exe" "" "$INSTDIR\inventia.ico"' "\n"
)


def render_nsi(version: str, dist: Path, stage: Path, icon: Path) -> str:
    """NSIS script text for the per-user installer; the server shortcut only when it is staged."""
    server = SERVER_SHORTCUT_LINE if (stage / f"inventia-server{EXE}").is_file() else ""
    return (
        NSI_TEMPLATE.replace("@CLOSE_RUNNING@", CLOSE_RUNNING)
        .replace("@SERVER_SHORTCUT@", server)
        .replace("@VERSION4@", re.match(r"\d+\.\d+\.\d+", version).group(0) + ".0")
        .replace("@VERSION@", version)
        .replace("@OUTFILE@", str(dist / "Inventia-Setup-x64.exe"))
        .replace("@STAGE@", str(stage))
        .replace("@ICON@", str(icon))
    )


def build_manifest(version: str, repo: str | None = None, now: datetime | None = None) -> dict:
    """version.json: every platform's artifact URLs, so the manifest is the same whichever job writes it."""
    repo = repo or os.environ.get("GITHUB_REPOSITORY", DEFAULT_REPOSITORY)
    base_url = f"https://github.com/{repo}/releases/download/v{version}"
    now = now or datetime.now(timezone.utc)
    return {
        "version": version,
        "release_date": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "notes": f"Inventia CAD {version} (alpha).",
        "installer_url": f"{base_url}/Inventia-Setup-x64.exe",
        "portable_url": f"{base_url}/Inventia-Portable-win64.zip",
        "linux_appimage_url": f"{base_url}/{package_linux.APPIMAGE_NAME}",
        "linux_tarball_url": f"{base_url}/{package_linux.TARBALL_NAME}",
    }


def write_manifest(dist: Path, version: str) -> None:
    (dist / "version.json").write_text(json.dumps(build_manifest(version), indent=2) + "\n", encoding="utf-8")
    log("Wrote version.json")


def write_checksums(dist: Path, names: list[str]) -> None:
    """`<file>.sha256` next to each file that Inventia downloads to update itself."""
    for name in names:
        (dist / f"{name}.sha256").write_text(f"{sha256_of(dist / name)}  {name}\n", encoding="ascii")
        log(f"Wrote {name}.sha256")


def resolve_version(cli: str | None) -> str:
    if cli:
        return cli
    m = re.match(r"^v?(\d+\.\d+\.\d+.*)$", os.environ.get("GITHUB_REF_NAME", ""))
    return m.group(1) if m else workspace_version()


def runtime_library_dirs() -> list[Path]:
    """Where release runtime libraries live: the release dir, the OCCT bin dir, and build.rs staging."""
    release = target_dir() / "release"
    dirs = [release, occt_bin_dir(occt_root())]
    dirs += sorted((release / "build").glob("inventia-kernel-*/out/occt_bin"))
    return dirs


def find_makensis() -> Path | None:
    on_path = shutil.which("makensis")
    if on_path:
        return Path(on_path)
    for env in ("ProgramFiles(x86)", "ProgramFiles"):
        base = os.environ.get(env)
        if base:
            cand = Path(base) / "NSIS" / "makensis.exe"
            if cand.is_file():
                return cand
    return None


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[1])
    ap.add_argument("--version")
    ap.add_argument("--output-dir", type=Path, default=REPO_ROOT / "dist")
    ap.add_argument(
        "--write-nsi-only",
        action="store_true",
        help="render <output-dir>/setup.nsi for an already staged <output-dir>/inventia-win64 and exit",
    )
    ap.add_argument("--download-appimagetool", action="store_true", help="Linux: fetch the pinned appimagetool")
    args = ap.parse_args()
    dist = args.output_dir.resolve()
    version = resolve_version(args.version)
    if args.write_nsi_only:
        dist.mkdir(parents=True, exist_ok=True)
        nsi = dist / "setup.nsi"
        nsi.write_text(render_nsi(version, dist, dist / "inventia-win64", ICON), encoding="utf-8-sig")
        log(f"Wrote {nsi}")
        return
    log(f"Target version: {version}")

    if IS_LINUX:
        # Linux: staged tree -> tar.gz + AppImage (deploy/package_linux.py); version.json lists them.
        dist.mkdir(parents=True, exist_ok=True)
        package_linux.package(dist, cargo_build_release(), args.download_appimagetool)
        write_manifest(dist, version)
        write_checksums(dist, [n for n in (package_linux.APPIMAGE_NAME, package_linux.TARBALL_NAME) if (dist / n).is_file()])
        for f in sorted(p for p in dist.iterdir() if p.is_file()):
            log(f"  - {f.name} ({size_mb(f)})")
        return

    # 1. Build
    release = cargo_build_release()

    # 2. Stage executables and docs
    stage = fresh_dir(dist / "inventia-win64")
    log("Staging executables and documentation...")
    for b in BINARIES:
        shutil.copy2(release / f"{b}{EXE}", stage)
    stage_documents(stage)

    # 3. Runtime libraries (first occurrence of each name wins)
    log("Staging runtime libraries...")
    available: dict[str, Path] = {}
    for d in runtime_library_dirs():
        for lib in sorted(d.iterdir()) if d.is_dir() else []:
            if lib.is_file() and is_runtime_library(lib.name):
                available.setdefault(lib.name.lower(), lib)
    # The SDK's folder also holds Tcl, database drivers, test tools...: ship what is loaded.
    # tbb12.dll looks for tbbmalloc.dll itself.
    needed = needed_libraries([stage / f"{b}{EXE}" for b in BINARIES], available, ("tbbmalloc.dll",))
    for name in sorted(needed):
        shutil.copy2(available[name], stage)
    log(f"Staged {len(needed)} runtime libraries.")
    if IS_WINDOWS and not (stage / "TKernel.dll").is_file():
        fail("TKernel.dll was not staged; run deploy/setup_occt.py first (or set OCCT_ROOT)")

    # 4. version.json (UTC, UTF-8 without BOM)
    write_manifest(dist, version)

    # 5. Portable ZIP
    zip_path = dist / "Inventia-Portable-win64.zip"
    zip_dir(stage, zip_path)
    log(f"Created {zip_path.name} ({size_mb(zip_path)})")

    # 6. NSIS installer
    installer = dist / "Inventia-Setup-x64.exe"
    if installer.exists():
        installer.unlink()
    makensis = find_makensis() if IS_WINDOWS else None
    if makensis:
        if not ICON.is_file():
            fail(f"{ICON} not found")
        nsi = dist / "setup.nsi"
        nsi.write_text(render_nsi(version, dist, stage, ICON), encoding="utf-8-sig")
        log(f"Compiling installer with {makensis} ...")
        run([str(makensis), "/V2", str(nsi)])
        if not installer.is_file():
            fail(f"NSIS finished but {installer} was not created")
        write_checksums(dist, [installer.name])
        nsi.unlink()
        log(f"Created {installer.name} ({size_mb(installer)})")
    else:
        log("WARNING: NSIS (makensis.exe) not found; no installer built (portable ZIP only).")

    log(f"Artifacts in {dist}:")
    for f in sorted(p for p in dist.iterdir() if p.is_file()):
        log(f"  - {f.name} ({size_mb(f)})")


if __name__ == "__main__":
    main()
