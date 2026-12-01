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
dependency_tables = (
    "dependencies",
    "dev-dependencies",
    "build-dependencies",
    "dev_dependencies",
    "build_dependencies",
)


def dependencies(manifest, directory):
    for scope in [manifest, *manifest.get("target", {}).values()]:
        for table in dependency_tables:
            for alias, declaration in scope.get(table, {}).items():
                if isinstance(declaration, dict) and declaration.get("workspace"):
                    yield alias, shared[alias], root
                else:
                    yield alias, declaration, directory


members = [root]
for member in workspace.get("members", []):
    members.extend(path.resolve() for path in root.glob(member))
excluded = {
    path.resolve()
    for pattern in workspace.get("exclude", [])
    for path in root.glob(pattern)
}

problems = []
seen = set()
while members:
    directory = members.pop()
    if directory in seen or any(directory.is_relative_to(path) for path in excluded):
        continue
    seen.add(directory)
    path = directory / "Cargo.toml"
    manifest = read_manifest(path)
    package = manifest.get("package")
    if package is None:
        continue
    for alias, declaration, origin in dependencies(manifest, directory):
        if not isinstance(declaration, dict):
            declaration = {}
        # Cargo also makes in-tree path dependencies workspace members.
        if "path" in declaration:
            dependency = (origin / declaration["path"]).resolve()
            if dependency.is_relative_to(root):
                members.append(dependency)
        if directory == root / "crates/atomic-core" and package["name"] == "atomic-agentic-core":
            continue
        name = declaration.get("package", alias)
        if name.startswith("codex-") or declaration.get("git") == repository:
            problems.append(f"{path.relative_to(root)}: {alias} ({name})")

if problems:
    print("Only atomic-core may depend on Codex:", file=sys.stderr)
    print(*sorted(set(problems)), sep="\n", file=sys.stderr)
    sys.exit(1)
