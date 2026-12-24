"""Standard-library tests for the Linux package recipe (`python -I deploy/test_package_linux.py`).

The package itself is built on Linux only (CI); these check the staging layout, the desktop entry,
AppRun, the tar.gz, the appimagetool command and the version.json entries without running cargo.
"""

import hashlib
import io
import sys
import tarfile
import tempfile
import unittest
from contextlib import redirect_stderr
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import build_installer as bi  # noqa: E402
import package_linux as pl  # noqa: E402


def fake_release(root: Path) -> tuple:
    rel = root / "release"
    occt = root / "occt-lib"
    rel.mkdir()
    occt.mkdir()
    for b in pl.BINARIES:
        (rel / b).write_bytes(b"\x7fELF")
    (rel / "libTKernel.so.8.0.2").write_bytes(b"occt")  # first occurrence wins
    (occt / "libTKernel.so.8.0.2").write_bytes(b"other")
    (occt / "libTKMath.so.8.0.2").write_bytes(b"math")
    (occt / "libQt5Core.so.5").write_bytes(b"qt")
    (occt / "notes.txt").write_text("x")
    return rel, [rel, occt]


class Stage(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.rel, self.libs = fake_release(self.root)
        self.stage = self.root / "dist" / pl.APPDIR_NAME
        self.names = pl.stage_tree(self.stage, self.rel, self.libs)

    def tearDown(self):
        self.tmp.cleanup()

    def test_layout_has_binaries_libraries_next_to_each_other(self):
        bindir = self.stage / "usr" / "bin"
        for b in pl.BINARIES:
            self.assertTrue((bindir / b).is_file(), b)
        self.assertEqual(self.names, ["libTKMath.so.8.0.2", "libTKernel.so.8.0.2"])
        self.assertEqual((bindir / "libTKernel.so.8.0.2").read_bytes(), b"occt")
        self.assertFalse((bindir / "libQt5Core.so.5").exists())
        self.assertFalse((bindir / "notes.txt").exists())

    def test_appimage_top_level_files(self):
        for name in ("AppRun", "inventia.desktop", "inventia.svg"):
            self.assertTrue((self.stage / name).is_file(), name)
        self.assertTrue((self.stage / "usr/share/applications/inventia.desktop").is_file())
        self.assertTrue((self.stage / "usr/share/icons/hicolor/scalable/apps/inventia.svg").is_file())

    def test_icon_comes_from_assets(self):
        self.assertEqual((self.stage / "inventia.svg").read_bytes(), pl.ICON_SVG.read_bytes())

    def test_missing_kernel_library_fails(self):
        (self.rel / "libTKernel.so.8.0.2").unlink()
        for p in self.libs[1].glob("libTKernel*"):
            p.unlink()
        err = io.StringIO()
        with redirect_stderr(err), self.assertRaises(SystemExit) as cm:
            pl.stage_tree(self.root / "other", self.rel, self.libs)
        self.assertNotEqual(cm.exception.code, 0)
        self.assertIn("libTKernel", err.getvalue())


class Texts(unittest.TestCase):
    def test_desktop_entry(self):
        lines = pl.render_desktop().splitlines()
        self.assertEqual(lines[0], "[Desktop Entry]")
        for want in ("Type=Application", "Name=Inventia CAD", "Exec=inventia-client", "Icon=inventia", "Terminal=false"):
            self.assertIn(want, lines)
        self.assertTrue(any(l.startswith("Categories=") and l.endswith(";") for l in lines))

    def test_apprun_sets_library_path_and_execs_the_client(self):
        text = pl.render_apprun()
        self.assertTrue(text.startswith("#!/bin/sh\n"))
        self.assertIn("LD_LIBRARY_PATH", text)
        self.assertIn('exec "$HERE/usr/bin/inventia-client" "$@"', text)
        self.assertNotIn("\r", text)


class Tarball(unittest.TestCase):
    def test_same_tree_under_one_root(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            rel, libs = fake_release(root)
            stage = root / pl.APPDIR_NAME
            pl.stage_tree(stage, rel, libs)
            tar = root / pl.TARBALL_NAME
            pl.write_tar_gz(stage, tar)
            with tarfile.open(tar) as tf:
                names = tf.getnames()
                self.assertTrue(all(n == pl.TARBALL_ROOT or n.startswith(pl.TARBALL_ROOT + "/") for n in names))
                for want in ("AppRun", "inventia.desktop", "usr/bin/inventia-client", "usr/bin/libTKernel.so.8.0.2"):
                    self.assertIn(f"{pl.TARBALL_ROOT}/{want}", names)
                self.assertTrue(all(m.uid == 0 and m.uname == "root" for m in tf.getmembers()))


class AppImageTool(unittest.TestCase):
    def test_command_shape(self):
        cmd = pl.appimagetool_command(Path("/x/appimagetool-x86_64.AppImage"), Path("/s"), Path("/o.AppImage"))
        self.assertEqual(cmd[1:], ["--appimage-extract-and-run", str(Path("/s")), str(Path("/o.AppImage"))])
        native = pl.appimagetool_command(Path("/usr/bin/appimagetool"), Path("/s"), Path("/o"))
        self.assertNotIn("--appimage-extract-and-run", native)

    def test_download_is_pinned_and_fails_closed_while_unpinned(self):
        self.assertIn(pl.APPIMAGETOOL_VERSION, pl.APPIMAGETOOL_URL)
        pin = pl.APPIMAGETOOL_SHA256
        self.assertTrue(pin == "" or (len(pin) == 64 and all(c in "0123456789abcdef" for c in pin)))
        with tempfile.TemporaryDirectory() as t:
            src = Path(t) / "tool"
            src.write_bytes(b"tool")
            dest = Path(t) / "dl"
            err = io.StringIO()
            with redirect_stderr(err), self.assertRaises(SystemExit):
                _common.download_verified(src.as_uri(), dest, "", "APPIMAGETOOL_SHA256")
            self.assertFalse(dest.exists())
            _common.download_verified(src.as_uri(), dest, hashlib.sha256(b"tool").hexdigest(), "X")
            self.assertTrue(dest.is_file())


class Manifest(unittest.TestCase):
    def test_lists_windows_and_linux_artifacts(self):
        m = bi.build_manifest("1.2.3", "o/r", datetime(2030, 1, 2, 3, 4, 5, tzinfo=timezone.utc))
        base = "https://github.com/o/r/releases/download/v1.2.3"
        self.assertEqual(m["version"], "1.2.3")
        self.assertEqual(m["release_date"], "2030-01-02T03:04:05Z")
        self.assertEqual(m["installer_url"], f"{base}/Inventia-Setup-x64.exe")
        self.assertEqual(m["portable_url"], f"{base}/Inventia-Portable-win64.zip")
        self.assertEqual(m["linux_appimage_url"], f"{base}/Inventia-x86_64.AppImage")
        self.assertEqual(m["linux_tarball_url"], f"{base}/Inventia-Portable-linux-x64.tar.gz")


if __name__ == "__main__":
    unittest.main()
