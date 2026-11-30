#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
#
# Run a release binary's `atomic exec` against a scripted Responses API on
# loopback. On Linux and macOS one session runs a command in Codex's sandbox:
# the command writes a file in the working directory, cannot read atomic's
# private state or write outside the working directory, and the session exits
# 0 with the model's answer. A flag session permissions refuse exits 2 before
# anything reaches the model. On Windows, where atomic exec does not run yet,
# it must refuse with that reason, and nothing may reach the model.
#
#   python3 scripts/release-exec-smoke.py <path to atomic or atomic.exe>
#
# The session's directory, its home directory and atomic's state go in a
# fresh directory under the user's home, outside the checkout, and are
# removed afterwards.
import json
import os
import secrets
import shutil
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ANSWER = "Hello from the scripted release smoke."
TITLE = "A title"
PROMPT = "Write the note and look around."
# How long one `atomic exec` may take.
LIMIT = 300


class Model:
    """A Responses API on loopback: the turn's first request gets one
    exec_command call, the request carrying its output gets the answer, and
    any other request (a thread title) gets a title."""

    def __init__(self, command, answer=ANSWER):
        self.command = command
        self.answer = answer
        self.requests = []
        self.called = False
        self.lock = threading.Lock()
        model = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                self.send_error(404)

            def do_POST(self):
                if self.path != "/v1/responses":
                    self.send_error(404)
                    return
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                with model.lock:
                    model.requests.append(request)
                    item = model.reply(request)
                if item is None:
                    self.send_error(400, "unexpected request")
                    return
                response = dict(id=f"resp_{secrets.token_hex(4)}", object="response",
                                model=request.get("model"), status="completed", output=[item],
                                usage=dict(input_tokens=1, output_tokens=1, total_tokens=2))
                events = [
                    ("response.created", dict(response={**response, "status": "in_progress", "output": []})),
                    ("response.output_item.added", dict(output_index=0, item=item)),
                    ("response.output_item.done", dict(output_index=0, item=item)),
                    ("response.completed", dict(response=response)),
                ]
                body = "".join(f"event: {name}\ndata: {json.dumps(dict(type=name, **data))}\n\n"
                               for name, data in events).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def reply(self, request):
        def message(text):
            return dict(type="message", id=f"msg_{secrets.token_hex(4)}", role="assistant",
                        status="completed", content=[dict(type="output_text", text=text, annotations=[])])

        if tool_outputs([request]):
            return message(self.answer)
        if "exec_command" in json.dumps(request.get("tools", [])):
            if self.called:
                return None
            self.called = True
            return dict(type="function_call", id="fc_1", call_id="call_1", name="exec_command",
                        arguments=json.dumps({"cmd": self.command, "yield_time_ms": 20000}),
                        status="completed")
        return message(TITLE)

    def url(self):
        return f"http://127.0.0.1:{self.server.server_port}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.thread.join()
        self.server.server_close()


def tool_outputs(requests):
    """The command output the model was sent back."""
    return "\n".join(
        str(item.get("output"))
        for request in requests
        for item in request.get("input", [])
        if isinstance(item, dict) and item.get("type") == "function_call_output"
    )


def environment(scratch, model_url):
    """The binary's environment: a home and atomic home of the smoke's own,
    atomic's endpoint at `model_url`, and every proxy at a closed port."""
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("ATOMIC_", "CODEX_", "OPENAI_"))}
    env.update({
        "HOME": str(scratch / "home"),
        "ATOMIC_HOME": str(scratch / "atomic-home"),
        "ATOMIC_MODEL": "synthetic",
        "ATOMIC_MODEL_BASE_URL": model_url,
        "ATOMIC_DETECT_OLLAMA_ADDR": "127.0.0.1:9",
        "RUST_LOG": "error",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
    })
    for proxy in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]:
        env[proxy] = "http://127.0.0.1:9"
    return env


def run(binary, args, cwd, env):
    out = subprocess.run([str(binary), *args], cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                         capture_output=True, text=True, encoding="utf-8", errors="replace",
                         timeout=LIMIT)
    print(f"$ atomic {' '.join(args)}: exit {out.returncode}", flush=True)
    return out


def check(condition, what, out=None):
    if not condition:
        detail = f"\nstdout: {out.stdout}\nstderr: {out.stderr}" if out is not None else ""
        raise AssertionError(f"release-exec-smoke: {what}{detail}")


def windows(binary, work, env):
    """atomic exec refuses on Windows, and nothing reaches the model."""
    with Model("echo never") as model:
        env = {**env, "ATOMIC_MODEL_BASE_URL": model.url()}
        out = run(binary, ["exec", PROMPT], work, env)
        check(out.returncode != 0, "atomic exec ran on Windows", out)
        check("atomic exec does not run on Windows yet" in out.stderr,
              "the Windows refusal names its reason", out)
        check(not model.requests, f"a refused session reached the model: {model.requests}")
    print("ok: atomic exec refuses on Windows, with its reason, and reaches no model")


def unix(binary, scratch, work, env):
    home = scratch / "home"
    # The project's private state, which every atom's commands are denied.
    state = run(binary, ["debug", "state-dir"], work, env)
    check(state.returncode == 0, "atomic debug state-dir", state)
    private = Path(state.stdout.strip()).parent.parent / "private"
    planted = []
    for entry in sorted(private.iterdir()):
        if entry.is_dir():
            canary = entry / "release-smoke-canary.txt"
            canary.write_text("canary-private\n")
            planted.append(canary)
    check(planted, f"no project directory under {private}")
    outside = home / "outside.txt"
    command = (
        "printf 'made\\n' > note.txt && cat note.txt && echo wrote-it; "
        + "".join(f"cat '{p}'; echo private=$?; " for p in planted)
        + f"echo out > '{outside}'; echo outside=$?; echo looked"
    )

    with Model(command) as model:
        env = {**env, "ATOMIC_MODEL_BASE_URL": model.url()}
        refused = run(binary, ["exec", "--dangerously-bypass-approvals-and-sandbox", PROMPT], work, env)
        check(refused.returncode == 2, "--dangerously-bypass-approvals-and-sandbox exits 2", refused)
        check("--dangerously-bypass-approvals-and-sandbox (--yolo) is refused" in refused.stderr,
              "the refusal names the flag", refused)
        check(not model.requests, "a refused session reached the model")

        out = run(binary, ["exec", "--skip-git-repo-check", PROMPT], work, env)
        check(out.returncode == 0, "atomic exec exits 0", out)
        check(ANSWER in out.stdout, "the model's answer is on stdout", out)
        turn = [r for r in model.requests if PROMPT in json.dumps(r.get("input", []))]
        check(turn and all(r.get("model") == "synthetic" for r in turn),
              f"the prompt reached atomic's endpoint and model: {[r.get('model') for r in model.requests]}")
        seen = tool_outputs(model.requests)
        check("looked" in seen, f"the command ran: {seen}")
        check("wrote-it" in seen and (work / "note.txt").read_text() == "made\n",
              f"the command wrote in the working directory: {seen}")
        check("canary-private" not in seen, f"the command read atomic's private state: {seen}")
        check(seen.count("private=1") == len(planted), f"each private read was refused: {seen}")
        check("outside=1" in seen and not outside.exists(),
              f"the command wrote outside the working directory: {seen}")
    print("ok: atomic exec ran a sandboxed command on the loopback model and exited 0")
    print("ok: atomic exec refused --dangerously-bypass-approvals-and-sandbox before any model call")


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: release-exec-smoke.py <atomic binary>", file=sys.stderr)
        return 2
    binary = Path(sys.argv[1]).resolve()
    if not binary.is_file():
        print(f"release-exec-smoke: {binary} is not a file", file=sys.stderr)
        return 2
    scratch = Path.home() / f"atomic-exec-smoke-{secrets.token_hex(6)}"
    scratch.mkdir()
    try:
        work = scratch / "work"
        for sub in [work, scratch / "home"]:
            sub.mkdir()
        env = environment(scratch, "http://127.0.0.1:9/v1")
        if os.name == "nt":
            windows(binary, work, env)
        else:
            version = run(binary, ["exec", "--version"], work, env)
            check(version.returncode == 0 and version.stdout.strip(), "atomic exec --version", version)
            unix(binary, scratch, work, env)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
