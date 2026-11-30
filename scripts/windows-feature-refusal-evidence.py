# SPDX-License-Identifier: Apache-2.0
"""Check two feature requests without starting either workflow."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

atomic = Path(sys.argv[1]).resolve()
expect_windows = os.name == "nt"
example = Path(__file__).resolve().parents[1] / "examples/15-coding-lanes"
expected = {
    "trial": "trial-merge checks need a confined execution sandbox",
    "controls": "controls proof requires a confined exec sandbox",
}
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    for name, refusal in expected.items():
        project = root / name
        project.mkdir()
        (project / "atomic.yaml").write_text("atomic: 1\nname: check-fixture\n")
        shutil.copytree(example / "atoms", project / "atoms")
        (project / "workflows").mkdir()
        review = {
            "reviewer": "lane-reviewer",
            "with": {"diff": "candidate.metadata.diff"},
            "rounds": 0,
            "self_review": {
                "atom": "lane-self-check",
                "with": {"diff": "candidate.metadata.diff"},
                "decision_points": ["check note"],
            },
        }
        if name == "trial":
            review["trial_merge"] = {"main": "refs/heads/main", "checks": [["echo", "hello"]]}
        else:
            review["self_review"].update({"selected_controls": ["fixture-note"], "controls_atom": "lane-controls-proof"})
        doc = {
            "atomic": 1, "name": "check-fixture",
            "input": {"$ref": "../atoms/lane-author.input.schema.yaml"},
            "output": {"$ref": "../atoms/lane-author.output.schema.yaml"},
            "steps": {"code": {"atom": "lane-author", "with": {"task": "input.task", "base": "input.base"},
                               "worktree": True, "coding": name == "trial", "review": review}},
            "returns": "steps.code.output",
        }
        (project / "workflows/note.workflow.yaml").write_text(json.dumps(doc))
        env = {**os.environ, "ATOMIC_HOME": str(root / ("state-" + name))}
        for key in ("GH_TOKEN", "GITHUB_TOKEN", "OPENAI_API_KEY"):
            env.pop(key, None)
        run = subprocess.run([str(atomic), "--json", "check", str(project)], cwd=project,
                             env=env, capture_output=True, text=True, timeout=45)
        text = " ".join((run.stdout + " " + run.stderr).split())
        print(name, "exit", run.returncode, text[:2500], flush=True)
        if expect_windows:
            assert run.returncode != 0, (name, refusal)
            error = json.loads(run.stdout)["error"]
            assert error["kind"] == "workflow.invalid", error
            at = "/review/trial_merge" if name == "trial" else "/review/self_review/controls_atom"
            assert at in error["description"] and refusal in error["description"], error
        elif name == "trial":
            assert run.returncode == 0 and json.loads(run.stdout)["checked"]["workflows"] == 1
        elif name == "controls":
            assert "needs a coding worktree and selected controls" in text, text
