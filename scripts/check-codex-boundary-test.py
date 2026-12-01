#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Exercise the workspace Codex boundary with tiny local manifests."""

import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class CodexBoundaryTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / "scripts").mkdir()
        shutil.copyfile(
            Path(__file__).with_name("check-codex-boundary.py"),
            self.root / "scripts/check-codex-boundary.py",
        )
        self.write("deps/codex.toml", '[codex]\nrepository = "https://example.invalid/codex"\n')

    def write(self, path, source):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(source, encoding="utf-8")

    def check(self):
        return subprocess.run(
            [sys.executable, self.root / "scripts/check-codex-boundary.py"],
            capture_output=True,
            text=True,
            check=False,
        )

    def test_follows_implicit_members_through_inherited_local_dependencies(self):
        self.write("Cargo.toml", """\
[workspace]
members = ["crates/atomic-core"]
exclude = ["vendor"]

[workspace.dependencies]
local = { path = "crates/implicit", package = "implicit" }
unused = { path = "unused" }
""")
        self.write("crates/atomic-core/Cargo.toml", """\
[package]
name = "atomic-agentic-core"
version = "0.1.0"

[dependencies]
codex-allowed = "1"

[target.'cfg(unix)'.build-dependencies]
local.workspace = true
""")
        self.write("crates/implicit/Cargo.toml", """\
[package]
name = "implicit"
version = "0.1.0"

[target.'cfg(unix)'.build-dependencies]
bridge = { path = "../bridge" }

[dependencies]
vendor = { path = "../../vendor/nested" }
""")
        self.write("crates/bridge/Cargo.toml", """\
[package]
name = "bridge"
version = "0.1.0"

[dev-dependencies]
upstream = { package = "codex-fixture", version = "1" }
""")
        self.write("vendor/nested/Cargo.toml", """\
[package]
name = "vendor"
version = "0.1.0"

[dependencies]
codex-vendor = "1"
""")

        self.write("unused/Cargo.toml", """\
[package]
name = "unused"
version = "0.1.0"

[dependencies]
codex-unused = "1"
""")

        result = self.check()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(
            result.stderr.splitlines(),
            [
                "Only atomic-core may depend on Codex:",
                "crates/bridge/Cargo.toml: upstream (codex-fixture)",
            ],
        )

        self.write("crates/bridge/Cargo.toml", '[package]\nname = "bridge"\nversion = "0.1.0"\n')
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
