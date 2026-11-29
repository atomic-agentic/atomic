#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
#
# Check a release binary against the example catalog with an empty PATH: it
# checks a copy of examples/08-templating and renders the two layouts whose
# prompts are built by a captured helper (atoms/layout.ts), and every rendered
# prompt must equal the snapshot tracked beside the example. With PATH empty
# nothing the binary needs can come from the machine it runs on: the Astro
# compiler and the helper isolate are both inside the binary.
#
#   python3 scripts/release-helper-smoke.py <path to atomic or atomic.exe>
#
# The copy and atomic's state go in a fresh directory under the user's home,
# outside the checkout, and are removed afterwards.
import importlib.util
import json
import os
import secrets
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/08-templating"
# Layouts B and C call the helper; layout A renders without one.
HELPER_LAYOUTS = ("B", "C")


def layouts_module():
    """The example's own test module, for its snapshot format and its cases."""
    spec = importlib.util.spec_from_file_location("prompt_layouts_test", EXAMPLE / "prompt_layouts_test.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: release-helper-smoke.py <atomic binary>", file=sys.stderr)
        return 2
    binary = Path(sys.argv[1]).resolve()
    if not binary.is_file():
        print(f"release-helper-smoke: {binary} is not a file", file=sys.stderr)
        return 2
    layouts = layouts_module()
    scratch = Path.home() / f"atomic-helper-smoke-{secrets.token_hex(6)}"
    scratch.mkdir()
    try:
        project = scratch / "project"
        layouts.copy_project(project)
        home = scratch / "home"
        env = {**os.environ, "PATH": "", "ATOMIC_HOME": str(home / "atomic"),
               # Nothing here may reach a model: keep host detection on loopback.
               "ATOMIC_DETECT_OLLAMA_ADDR": "127.0.0.1:9"}
        if os.name == "nt":
            env.pop("HOME", None)
        else:
            env["HOME"] = str(home)
        for name in [n for n in env if n.startswith("ATOMIC_MODEL")]:
            del env[name]

        def run(*arguments: str) -> str:
            done = subprocess.run([str(binary), *arguments], cwd=project, env=env, capture_output=True,
                                  encoding="utf-8", timeout=180)
            if done.returncode != 0:
                raise SystemExit(f"release-helper-smoke: atomic {' '.join(arguments)} exited "
                                 f"{done.returncode} with PATH empty:\n{done.stderr}")
            return done.stdout

        checked = run("check")
        if "3 Astro atoms" not in checked:
            raise SystemExit(f"release-helper-smoke: atomic check printed {checked!r}")
        print(f"ok   atomic check with PATH empty: {checked.strip().splitlines()[-1]}")

        failures = 0
        for layout in HELPER_LAYOUTS:
            atom = layouts.ATOMS[layout]
            for case in layouts.CASES:
                document = json.loads(run("render", atom, "--input",
                                          f"fixtures/triage-findings/{case}.input.json", "--preview-helpers"))
                bound = layouts.bindings(document["user"])
                render = {"developer": document["developer"], "user": document["user"], "bindings": bound,
                          "pointers": layouts.pointers(document["developer"])}
                text = (f"== layout {layout} {layouts.LAYOUTS[layout]} — case {case} ==\n"
                        + "== developer turn (instructions; pointers, never values) ==\n"
                        + layouts.normalize(document["developer"])
                        + "\n== user turn (bound external values) ==\n"
                        + layouts.normalize(document["user"])
                        + "\n== bindings, in render order ==\n"
                        + layouts.snapshot(bound)
                        + "== grouping, as rendered ==\n"
                        + layouts.grouping_view(layout, render))
                name = f"{layouts.LAYOUTS[layout]}__{case}"
                tracked = (layouts.SNAPSHOT_DIRECTORY / f"{name}.txt").read_text(encoding="utf-8")
                if text == tracked:
                    print(f"ok   render {atom} {case} with PATH empty matches snapshots/{name}.txt")
                else:
                    print(f"FAIL render {atom} {case} with PATH empty differs from snapshots/{name}.txt")
                    failures += 1
        if failures:
            return 1
        print("release-helper-smoke: the catalog checks and its helper atom renders with PATH empty")
        return 0
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
