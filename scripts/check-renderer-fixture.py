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
ENTRY = f"{FIXTURE}/agent.tsx"


def check():
    manifest = json.loads((ROOT / FIXTURE / "renderer-manifest.json").read_text())
    graph = json.loads((ROOT / FIXTURE / "renderer-graph.json").read_text())
    if graph["entry"] != SCHEME + ENTRY or SCHEME + ENTRY not in graph["modules"]:
        raise ValueError("missing renderer entry point")

    sources = {"atomal/deno.json", "atomal/deno.lock", f"{FIXTURE}/bundle.ts"}
    for url in graph["modules"]:
        if url.startswith(SCHEME + "npm/"):
            continue
        if not (url == SCHEME + ENTRY or url.startswith(SCHEME + "atomal/src/")):
            raise ValueError(f"unexpected renderer module {url}")
        sources.add(url.removeprefix(SCHEME))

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
