#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check the sources and generated assets for the native renderer fixture."""

import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FIXTURE = "crates/atomic/tests/fixtures/renderer"
SCHEME = "atomic-renderer:///"
ENTRIES = {
    "entry": f"{FIXTURE}/agent.tsx",
    "codexEntry": f"{FIXTURE}/codex_agent.tsx",
}


def check():
    manifest = json.loads((ROOT / FIXTURE / "renderer-manifest.json").read_text())
    graph = json.loads((ROOT / FIXTURE / "renderer-graph.json").read_text())
    entry_urls = {SCHEME + name for name in ENTRIES.values()}
    for field, name in ENTRIES.items():
        if graph[field] != SCHEME + name or SCHEME + name not in graph["modules"]:
            raise ValueError(f"missing renderer entry point {name}")

    example_urls = {
        SCHEME + "atomal/examples/fix_ci/fix_ci.tsx",
        SCHEME + "atomal/examples/migrate/migrate_temporal.tsx",
    }
    if not example_urls.issubset(graph["modules"]):
        raise ValueError("missing captured renderer example")
    sources = {"atomal/deno.json", "atomal/deno.lock", f"{FIXTURE}/bundle.ts"}
    for url in graph["modules"]:
        if not url.startswith(SCHEME):
            raise ValueError(f"unexpected renderer module scheme: {url}")
        rel = url.removeprefix(SCHEME)
        parts = rel.split("/")
        if any(part in ("", ".", "..") for part in parts):
            raise ValueError(f"non-canonical renderer module URL: {url}")
        if url.startswith(SCHEME + "npm/"):
            continue
        if (
            url.startswith((
                SCHEME + "atomal/src/refhost/",
                SCHEME + "atomal/src/renderer/testing/",
                SCHEME + "atomal/src/channel/testing/",
                SCHEME + "atomal/src/conformance/",
            ))
            or rel.endswith(("_test.ts", "_test.tsx"))
        ):
            raise ValueError(f"native renderer bundle contains a test host module: {url}")
        if not (url in entry_urls | example_urls or url.startswith(SCHEME + "atomal/src/")):
            raise ValueError(f"unexpected renderer module {url}")
        sources.add(rel)

    outputs = {f"{FIXTURE}/react.mjs", f"{FIXTURE}/renderer-graph.json"}
    for kind, paths in [("inputs", sources), ("outputs", outputs)]:
        digests = manifest[kind]
        if set(digests) != paths:
            raise ValueError(f"manifest {kind} differ: {sorted(paths.symmetric_difference(digests))}")
        for name in sorted(paths):
            path = (ROOT / name).resolve()
            if not path.is_relative_to(ROOT):
                raise ValueError(f"{name} resolves outside the repository")
            if hashlib.sha256(path.read_bytes()).hexdigest() != digests[name]:
                raise ValueError(f"{name} differs from the fixture manifest")


try:
    check()
except (KeyError, OSError, ValueError) as error:
    sys.exit(f"{error}. Regenerate the fixture using the command in {FIXTURE}/bundle.ts.")
print("native renderer sources and generated fixture match")
