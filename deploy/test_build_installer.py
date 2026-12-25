"""Standard-library tests for the NSIS script renderer (`python -I deploy/test_build_installer.py`)."""

import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import build_installer as bi  # noqa: E402


class RenderNsi(unittest.TestCase):
    def render(self, with_server: bool) -> str:
        with tempfile.TemporaryDirectory() as t:
            stage = Path(t) / "inventia-win64"
            stage.mkdir()
            if with_server:
                (stage / f"inventia-server{bi.EXE}").write_bytes(b"")
            return bi.render_nsi("1.2.3", Path(t), stage, bi.ICON)

    def test_per_user_icon_and_no_placeholders(self):
        text = self.render(True)
        self.assertIn("RequestExecutionLevel user", text)
        self.assertIn("HKCU", text)
        self.assertIn("inventia.ico", text)
        self.assertIn('APP_VERSION "1.2.3"', text)
        self.assertIn('VIProductVersion "1.2.3.0"', text)
        self.assertNotIn("@", text)

    def test_running_programs_are_closed_before_files_change(self):
        text = self.render(True)
        install, uninstall = text.index("  Call CloseRunning"), text.index("  Call un.CloseRunning")
        self.assertLess(install, text.index("File /r"))
        self.assertLess(uninstall, text.index('RMDir /r "$INSTDIR"'))

    def test_an_update_starts_inventia_again(self):
        text = self.render(True)
        self.assertIn('"/RESTART"', text)
        self.assertIn("Function .onInstSuccess", text)

    def test_checksums_are_written_next_to_the_files(self):
        import hashlib

        with tempfile.TemporaryDirectory() as t:
            (Path(t) / "a.exe").write_bytes(b"abc")
            bi.write_checksums(Path(t), ["a.exe"])
            self.assertEqual((Path(t) / "a.exe.sha256").read_text().split(), [hashlib.sha256(b"abc").hexdigest(), "a.exe"])

    def test_server_shortcut_only_when_staged(self):
        self.assertIn("Inventia Server.lnk", self.render(True))
        self.assertNotIn("Inventia Server.lnk", self.render(False))

    @unittest.skipUnless(sys.platform == "win32", "Windows executables")
    def test_only_loaded_libraries_are_needed(self):
        import _common

        exe = Path(sys.executable)
        self.assertIn("kernel32.dll", _common.pe_imports(exe) + _common.pe_imports(next(exe.parent.glob("python3?*.dll"))))
        available = {p.name.lower(): p for p in exe.parent.glob("*.dll")}
        available["unrelated.dll"] = exe
        needed = _common.needed_libraries([exe], available)
        self.assertTrue(any(n.startswith("python3") for n in needed), needed)
        self.assertNotIn("unrelated.dll", needed)
        self.assertIn("unrelated.dll", _common.needed_libraries([exe], available, ("unrelated.dll",)))


if __name__ == "__main__":
    unittest.main()
