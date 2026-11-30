#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check the extracted Apple Silicon release on a fresh macOS runner."""

import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def exercise(archive, sbom, scratch):
    with tarfile.open(archive) as bundle:
        bundle.extractall(scratch, filter="data")
    binary = scratch / archive.name.removesuffix(".tar.gz") / "atomic"
    components = json.loads(sbom.read_bytes())["metadata"]["component"]["components"]
    app, = [c for c in components if c["name"] == "atomic" and c["type"] == "application"]
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    if {"alg": "SHA-256", "content": digest} not in app["hashes"]:
        raise ValueError("the extracted binary does not match its SBOM")
    print(f"Extracted atomic SHA-256 {digest}", flush=True)

    home = scratch / "home"
    home.mkdir()
    env = {**os.environ, "HOME": str(home), "ATOMIC_HOME": str(scratch / "state"),
           "ATOMIC_CREDENTIAL_STORE": "file", "ATOMIC_MODEL": "synthetic",
           "ATOMIC_MODEL_BASE_URL": "http://127.0.0.1:1/v1"}

    def run(*args, cwd, extra_env=None, **options):
        return subprocess.run(args, cwd=cwd, env={**env, **(extra_env or {})},
                              check=True, timeout=180, **options)

    run(binary, "--version", cwd=scratch)
    fixture = scratch / "fixture"
    run(sys.executable, ROOT / "examples/02-change-request/tools/prepare_fixture.py", fixture,
        cwd=scratch)
    project = fixture / "project"
    run(binary, "check", cwd=project)
    run(binary, "render", "atoms/implement-step.atom.astro", "--input",
        "fixtures/implement-step/quantity.input.json", cwd=project)

    for region in ["eu-west", "us-east"]:
        result = run(binary, "render", "atoms/context-reply.atom.astro", "--input",
                     "fixtures/context-reply/ordinary.input.json", "--context-settings",
                     "context.settings.json", "--run-id", "macos-context-smoke",
                     cwd=ROOT / "examples/12-execution-context", extra_env={"SUPPORT_REGION": region},
                     capture_output=True, text=True)
        regions = re.findall(r'<(data-[0-9a-f]+) path="context\.env\.SUPPORT_REGION" origin="team">([^<]+)</\1>',
                             json.loads(result.stdout)["user"])
        if [value for _, value in regions] != ["eu-west"]:
            raise ValueError("the rendered prompt did not reuse the first context snapshot")
    print("Both context renders used the first snapshot's region, eu-west", flush=True)
    run(sys.executable, ROOT / "scripts/release-helper-smoke.py", binary, cwd=scratch)


if __name__ == "__main__":
    archive, sbom = map(Path, sys.argv[1:])
    with tempfile.TemporaryDirectory(prefix="atomic macOS smoke ", dir=Path.home()) as folder:
        exercise(archive, sbom, Path(folder))
