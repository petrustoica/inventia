"""Standard-library tests for the OCCT staging script (`python -I deploy/test_setup_occt.py`)."""

import hashlib
import io
import sys
import tarfile
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import setup_occt as so  # noqa: E402


def make_tar(path: Path, members: list) -> None:
    """`members`: (name, kind, payload) with kind "file" (payload = bytes), "dir" or "symlink"
    (payload = link target)."""
    with tarfile.open(path, "w:gz") as tf:
        for name, kind, payload in members:
            info = tarfile.TarInfo(name)
            if kind == "file":
                info.size = len(payload)
                tf.addfile(info, io.BytesIO(payload))
            elif kind == "dir":
                info.type = tarfile.DIRTYPE
                tf.addfile(info)
            else:
                info.type = tarfile.SYMTYPE
                info.linkname = payload
                tf.addfile(info)


class Fails(unittest.TestCase):
    def assert_fails(self, fn, *args) -> str:
        err = io.StringIO()
        with redirect_stderr(err), self.assertRaises(SystemExit) as cm:
            fn(*args)
        self.assertNotEqual(cm.exception.code, 0)
        return err.getvalue()


class Sha256(Fails):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.file = Path(self.tmp.name) / "occt.tar.gz"
        self.file.write_bytes(b"occt source")
        self.digest = hashlib.sha256(b"occt source").hexdigest()

    def tearDown(self):
        self.tmp.cleanup()

    def test_matching_pin_keeps_the_file(self):
        so.verify_sha256(self.file, self.digest.upper())
        self.assertTrue(self.file.is_file())

    def test_empty_pin_fails_closed_and_prints_the_hash(self):
        msg = self.assert_fails(so.verify_sha256, self.file, "")
        self.assertIn(self.digest, msg)
        self.assertFalse(self.file.exists())

    def test_mismatch_deletes_the_file(self):
        self.assert_fails(so.verify_sha256, self.file, "0" * 64)
        self.assertFalse(self.file.exists())

    def test_malformed_pin_fails(self):
        self.assert_fails(so.verify_sha256, self.file, "not-a-hash")
        self.assertFalse(self.file.exists())

    def test_shipped_pin_is_empty_or_a_sha256(self):
        pin = _common.OCCT_SOURCE_SHA256
        self.assertTrue(pin == "" or (len(pin) == 64 and all(c in "0123456789abcdef" for c in pin)))


class SafeExtract(Fails):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def test_extracts_a_source_tree_and_finds_its_root(self):
        tar = self.root / "ok.tar.gz"
        make_tar(tar, [
            ("OCCT-8_0_2", "dir", None),
            ("OCCT-8_0_2/CMakeLists.txt", "file", b"project(OCCT)"),
            ("OCCT-8_0_2/src/a.cxx", "file", b"int a;"),
            ("OCCT-8_0_2/link", "symlink", "src/a.cxx"),
        ])
        so.safe_extract_tar(tar, self.root / "out")
        src = so.find_source_root(self.root / "out")
        self.assertEqual(src.name, "OCCT-8_0_2")
        self.assertEqual((src / "src" / "a.cxx").read_bytes(), b"int a;")

    def test_refuses_parent_paths(self):
        tar = self.root / "evil.tar.gz"
        make_tar(tar, [("../evil.txt", "file", b"x")])
        self.assert_fails(so.safe_extract_tar, tar, self.root / "out")
        self.assertFalse((self.root / "evil.txt").exists())

    def test_refuses_absolute_paths_and_escaping_links(self):
        for name, members in {
            "abs": [("/tmp/evil.txt", "file", b"x")],
            "link-abs": [("d/link", "symlink", "/etc/passwd")],
            "link-up": [("d/link", "symlink", "../../outside")],
        }.items():
            tar = self.root / f"{name}.tar.gz"
            make_tar(tar, members)
            self.assert_fails(so.safe_extract_tar, tar, self.root / name)

    def test_missing_cmakelists_fails(self):
        (self.root / "out" / "nothing").mkdir(parents=True)
        self.assert_fails(so.find_source_root, self.root / "out")


class Layout(unittest.TestCase):
    def test_per_platform_sdk_roots_and_library_dirs(self):
        win = _common.default_occt_root(windows=True)
        lin = _common.default_occt_root(windows=False)
        self.assertEqual(win.name, "opencascade-8.0.2-vc14-64")
        self.assertEqual(lin.name, "opencascade-8.0.2-linux-x64")
        self.assertEqual(_common.occt_bin_dir(win, windows=True), win / "win64" / "vc14" / "bin")
        self.assertEqual(_common.occt_bin_dir(lin, windows=False), lin / "lib")

    def test_linux_sdk_ready_needs_header_and_kernel_library(self):
        with tempfile.TemporaryDirectory() as t:
            root = Path(t)
            self.assertFalse(so.linux_sdk_ready(root))
            (root / "include" / "opencascade").mkdir(parents=True)
            (root / "include" / "opencascade" / "Standard_Version.hxx").write_text("")
            self.assertFalse(so.linux_sdk_ready(root))
            (root / "lib").mkdir()
            (root / "lib" / "libTKernel.so").write_bytes(b"")
            self.assertTrue(so.linux_sdk_ready(root))

    def test_source_url_is_the_pinned_version(self):
        self.assertTrue(_common.OCCT_SOURCE_URL.startswith("https://github.com/Open-Cascade-SAS/OCCT/"))
        self.assertIn(f"/{_common.OCCT_TAG}.tar.gz", _common.OCCT_SOURCE_URL)

    def test_linux_runtime_libraries_are_packaged(self):
        for name in ("libTKernel.so", "libTKernel.so.8.0", "libTKernel.so.8.0.2"):
            self.assertTrue(_common.is_runtime_library(name), name)


class CMakeRecipe(unittest.TestCase):
    def setUp(self):
        self.args = so.cmake_configure_args(Path("/src"), Path("/build"), Path("/sdk"))

    def test_shared_release_install_into_the_sdk_root(self):
        a = self.args
        self.assertEqual(a[0], "cmake")
        self.assertIn("-DCMAKE_BUILD_TYPE=Release", a)
        self.assertIn("-DBUILD_LIBRARY_TYPE=Shared", a)
        self.assertIn(f"-DCMAKE_INSTALL_PREFIX={Path('/sdk')}", a)
        self.assertIn("-DINSTALL_DIR_LIB=lib", a)
        self.assertIn("-DINSTALL_DIR_INCLUDE=include/opencascade", a)

    def test_no_draw_harness_and_origin_rpath(self):
        self.assertIn("-DBUILD_MODULE_Draw=OFF", self.args)
        self.assertIn("-DCMAKE_INSTALL_RPATH=$ORIGIN", self.args)

    def test_optional_third_party_dependencies_are_off(self):
        for opt in ("USE_TK", "USE_FREETYPE", "USE_FREEIMAGE", "USE_FFMPEG", "USE_TBB", "USE_VTK", "USE_OPENGL", "USE_XLIB"):
            self.assertIn(f"-D{opt}=OFF", self.args)


class WindowsArchivePins(Fails):
    """Every archive the Windows path downloads goes through the SHA-256 check."""

    def test_shipped_pins_are_empty_or_a_sha256(self):
        for pin in (_common.OCCT_SDK_ZIP_SHA256, _common.OCCT_3RDPARTY_ZIP_SHA256):
            self.assertTrue(pin == "" or (len(pin) == 64 and all(c in "0123456789abcdef" for c in pin)))

    def test_both_archives_are_downloaded_with_their_own_pin(self):
        calls = []

        def fake(url, dest, pin, pin_name):
            calls.append((url.rsplit("/", 1)[1], pin, pin_name))
            dest.write_bytes(b"")  # not a zip: stops the run right after the first check
            raise SystemExit(1)

        real, so.download_verified = so.download_verified, fake
        try:
            for archive, pin_name in ((so.SDK_ZIP, "OCCT_SDK_ZIP_SHA256"), (so.THIRDPARTY_ZIP, "OCCT_3RDPARTY_ZIP_SHA256")):
                calls.clear()
                with tempfile.TemporaryDirectory() as t, self.assertRaises(SystemExit):
                    old_base, so.OCCT_BASE = so.OCCT_BASE, Path(t)
                    old_root = so.default_occt_root
                    so.default_occt_root = lambda windows=False, t=t, a=archive: Path(t) / ("sdk" if a == so.SDK_ZIP else "sdk3")
                    try:
                        if archive == so.THIRDPARTY_ZIP:  # SDK header present, so only the 3rdparty archive is fetched
                            hdr = Path(t) / "sdk3" / "inc"
                            hdr.mkdir(parents=True)
                            (hdr / "Standard_Version.hxx").write_text("")
                        so.setup_windows_prebuilt(False)
                    finally:
                        so.OCCT_BASE, so.default_occt_root = old_base, old_root
                self.assertEqual(calls[0][0], archive)
                self.assertEqual(calls[0][2], pin_name)
        finally:
            so.download_verified = real

    def test_unpinned_archive_is_deleted_and_fails(self):
        with tempfile.TemporaryDirectory() as t:
            src = Path(t) / "src.zip"
            src.write_bytes(b"zip")
            dest = Path(t) / "dl.zip"
            msg = self.assert_fails(_common.download_verified, src.as_uri(), dest, "", "OCCT_SDK_ZIP_SHA256")
            self.assertIn("OCCT_SDK_ZIP_SHA256", msg)
            self.assertIn(hashlib.sha256(b"zip").hexdigest(), msg)
            self.assertFalse(dest.exists())


if __name__ == "__main__":
    unittest.main()
