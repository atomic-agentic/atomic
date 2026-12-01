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
        self.root = Path(temporary.name) / "workspace"
        (self.root / "scripts").mkdir(parents=True)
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
members = ["crates/atomic-core", "vendor/explicit"]
exclude = ["vendor", "crates/br*"]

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

        self.write("vendor/explicit/Cargo.toml", """\
[package]
name = "explicit"
version = "0.1.0"

[dependencies]
codex-explicit = "1"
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
                "vendor/explicit/Cargo.toml: codex-explicit (codex-explicit)",
            ],
        )

        self.write("crates/bridge/Cargo.toml", '[package]\nname = "bridge"\nversion = "0.1.0"\n')
        self.write("vendor/explicit/Cargo.toml", '[package]\nname = "explicit"\nversion = "0.1.0"\n')
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)


    def test_follows_an_external_path_member_that_selects_this_workspace(self):
        self.write("Cargo.toml", """\
[workspace]
members = ["member"]
""")
        self.write("member/Cargo.toml", """\
[package]
name = "member"
version = "0.1.0"

[dependencies]
external = { path = "../../external" }
""")
        external = """\
[package]
name = "external"
version = "0.1.0"

[dependencies]
codex-external = "1"
"""
        self.write("../external/Cargo.toml", external)
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)

        self.write("../external/Cargo.toml", external.replace('[package]', '[package]\nworkspace = "../workspace"'))
        result = self.check()
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(
            result.stderr.splitlines(),
            [
                "Only atomic-core may depend on Codex:",
                "../external/Cargo.toml: codex-external (codex-external)",
            ],
        )


if __name__ == "__main__":
    unittest.main()
