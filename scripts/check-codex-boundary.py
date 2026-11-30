#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check that workspace crates reach Codex through atomic-core."""

import sys
import tomllib
from pathlib import Path


def read_manifest(path):
    with path.open("rb") as manifest:
        return tomllib.load(manifest)


root = Path(__file__).resolve().parent.parent
root_manifest = root / "Cargo.toml"
workspace = read_manifest(root_manifest)["workspace"]
repository = read_manifest(root / "deps/codex.toml")["codex"]["repository"]
shared = workspace.get("dependencies", {})
dependency_tables = ("dependencies", "dev-dependencies", "build-dependencies")
manifests = {root_manifest}
for member in workspace["members"]:
    manifests.update(path / "Cargo.toml" for path in root.glob(member))
for excluded in workspace.get("exclude", []):
    manifests.difference_update(path / "Cargo.toml" for path in root.glob(excluded))

problems = []
for path in sorted(manifests):
    manifest = read_manifest(path)
    package = manifest.get("package")
    if package is None or package["name"] == "atomic-agentic-core":
        continue
    for scope in [manifest, *manifest.get("target", {}).values()]:
        for table in dependency_tables:
            for alias, declaration in scope.get(table, {}).items():
                if isinstance(declaration, dict) and declaration.get("workspace"):
                    declaration = shared[alias]
                if not isinstance(declaration, dict):
                    declaration = {}
                name = declaration.get("package", alias)
                if name.startswith("codex-") or declaration.get("git") == repository:
                    problems.append(f"{path.relative_to(root)}: {alias} ({name})")

if problems:
    print("Only atomic-core may depend on Codex:", file=sys.stderr)
    print(*sorted(set(problems)), sep="\n", file=sys.stderr)
    sys.exit(1)
