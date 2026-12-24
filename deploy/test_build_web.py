"""Standard-library tests for the web client build (`python -I deploy/test_build_web.py`).

They check the Cargo.lock version lookup that picks the wasm-bindgen-cli version, without running
cargo or wasm-bindgen.
"""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import _common  # noqa: E402
import build_web as bw  # noqa: E402

LOCK = """
[[package]]
name = "wasm-bindgen-backend"
version = "0.2.99"

[[package]]
name = "wasm-bindgen"
version = "0.2.130"
source = "registry+https://github.com/rust-lang/crates.io-index"
"""


class LockedVersion(unittest.TestCase):
    def test_exact_crate_name_only(self):
        self.assertEqual(bw.locked_version(LOCK, "wasm-bindgen"), "0.2.130")
        self.assertEqual(bw.locked_version(LOCK, "wasm-bindgen-backend"), "0.2.99")
        self.assertIsNone(bw.locked_version(LOCK, "wasm"))

    def test_repository_lock_pins_wasm_bindgen(self):
        text = (_common.REPO_ROOT / "Cargo.lock").read_text(encoding="utf-8")
        self.assertRegex(bw.locked_version(text, "wasm-bindgen") or "", r"^\d+\.\d+\.\d+$")

    def test_static_page_loads_the_generated_module(self):
        html = (bw.WEB_DIR / "index.html").read_text(encoding="utf-8")
        self.assertIn(f"./{bw.WASM_NAME}.js", html)
        self.assertIn('start("inventia_canvas")', html)
        self.assertIn('id="inventia_canvas"', html)


if __name__ == "__main__":
    unittest.main()
