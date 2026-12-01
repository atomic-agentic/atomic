#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check that workspace crates reach Codex through atomic-core."""

import os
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


def belongs_to_workspace(directory):
    if directory.is_relative_to(root):
        return True
    path = directory / "Cargo.toml"
    if not path.is_file():
        return False
    workspace_root = read_manifest(path).get("package", {}).get("workspace")
    return workspace_root is not None and (directory / workspace_root).resolve() == root


member_patterns = workspace.get("members", [])
members = [root, *(path.resolve() for pattern in member_patterns for path in root.glob(pattern))]
# Cargo compares literal paths for exclusions and honors a matching member prefix.
excluded = [(root / path).resolve() for path in workspace.get("exclude", [])]
member_prefixes = [(root / path).resolve() for path in member_patterns]

problems = []
seen = set()
while members:
    directory = members.pop()
    if directory in seen:
        continue
    if any(directory.is_relative_to(path) for path in excluded) and not any(
        directory.is_relative_to(path) for path in member_prefixes
    ):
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
            if belongs_to_workspace(dependency):
                members.append(dependency)
        if directory == root / "crates/atomic-core" and package["name"] == "atomic-agentic-core":
            continue
        name = declaration.get("package", alias)
        if name.startswith("codex-") or declaration.get("git") == repository:
            problems.append(f"{os.path.relpath(path, root)}: {alias} ({name})")

if problems:
    print("Only atomic-core may depend on Codex:", file=sys.stderr)
    print(*sorted(set(problems)), sep="\n", file=sys.stderr)
    sys.exit(1)
