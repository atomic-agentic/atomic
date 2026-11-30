#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
#
# Open a release binary's Codex terminal client the way a person does, with
# bare `atomic` in a project, against a scripted Responses API on loopback.
# On Linux and macOS, on a pseudo-terminal of its own: the client must draw
# its composer, send a typed prompt to the model on the project's model,
# draw the answer, and quit on Ctrl-C twice, and atomic must exit 0 having
# stopped the project's runtime. On Windows, where the client does not open
# yet, bare `atomic` on a console must say so and serve with no client.
#
#   python3 scripts/release-client-smoke.py <path to atomic or atomic.exe>
#
# The project, its home directory and atomic's state go in a fresh
# directory under the user's home, outside the checkout, and are removed
# afterwards.
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ANSWER = "Hello from the scripted release smoke."
PROMPT = "Say hello from the release smoke."
OPENING = ("atomic: opening Codex's terminal client on this project's app-server; closing it "
           "stops this project's runtime")
CLOSED = "atomic: Codex's terminal client closed"
NOT_ON_WINDOWS = "atomic: Codex's terminal client does not open on Windows yet"
SERVING = "serving until stopped"


class Model:
    """A Responses API on loopback that answers every request with ANSWER."""

    def __init__(self):
        self.requests = []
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
                model.requests.append(request)
                item = dict(type="message", id=f"msg_{secrets.token_hex(4)}", role="assistant",
                            status="completed",
                            content=[dict(type="output_text", text=ANSWER, annotations=[])])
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

    def url(self):
        return f"http://127.0.0.1:{self.server.server_port}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.server.shutdown()
        self.thread.join()
        self.server.server_close()


def check(condition, what):
    if not condition:
        raise AssertionError(f"release-client-smoke: {what}")


def environment(scratch, model_url):
    """A home and atomic home of the smoke's own, atomic's endpoint at
    `model_url`, and every proxy at a closed port on loopback."""
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("ATOMIC_", "CODEX_", "OPENAI_", "XDG_"))}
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


def plain(raw):
    """What a terminal shows of `raw`: escape sequences removed."""
    text = raw.decode("utf-8", "replace")
    text = re.sub(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", "", text)
    text = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", " ", text)
    text = re.sub(r"\x1b.", "", text)
    return "".join(c for c in text if c == "\n" or c >= " ")


# What the client asks its terminal, and what a terminal answers.
QUERIES = [
    (b"\x1b[6n", b"\x1b[1;1R"),
    (b"\x1b[?u", b"\x1b[?0u"),
    (b"\x1b[c", b"\x1b[?62;22c"),
    (b"\x1b[0c", b"\x1b[?62;22c"),
    (b"\x1b]10;?", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
    (b"\x1b]11;?", b"\x1b]11;rgb:0000/0000/0000\x1b\\"),
]


class Terminal:
    """`command` on a pseudo-terminal of its own, its controlling terminal,
    40 rows by 120 columns: what it drew so far, and what is typed into it."""

    def __init__(self, command, cwd, env):
        import fcntl
        import pty
        import struct
        import termios
        controller, device = pty.openpty()
        fcntl.ioctl(device, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

        def controlling():
            os.setsid()
            fcntl.ioctl(0, termios.TIOCSCTTY, 0)

        self.process = subprocess.Popen(command, cwd=cwd, env={**env, "TERM": "xterm-256color"},
                                        stdin=device, stdout=device, stderr=device,
                                        preexec_fn=controlling, close_fds=True)
        os.close(device)
        os.set_blocking(controller, False)
        self.controller = controller
        self.screen = b""
        self.trusted = False

    def pump(self):
        while True:
            try:
                chunk = os.read(self.controller, 65536)
            except BlockingIOError:
                break
            except OSError:
                # The device side closed: the process is exiting.
                break
            if not chunk:
                break
            for query, reply in QUERIES:
                if query in chunk:
                    os.write(self.controller, reply)
            self.screen += chunk
        if not self.trusted and "Trust this folder?" in self.text():
            time.sleep(0.3)
            os.write(self.controller, b"\r")
            self.trusted = True

    def text(self):
        return plain(self.screen)

    def wait_until(self, patience, seen):
        until = time.monotonic() + patience
        while True:
            self.pump()
            if seen(self.text()):
                return True
            if self.process.poll() is not None or time.monotonic() > until:
                return False
            time.sleep(0.05)

    def type(self, keys):
        os.write(self.controller, keys)

    def close(self):
        if self.process.poll() is None:
            self.process.kill()
            self.process.wait()
        os.close(self.controller)


def unix(binary, project, env, model):
    term = Terminal([str(binary)], project, env)
    try:
        def composer(text):
            at = text.find(OPENING)
            return at >= 0 and ("synthetic" in text[at:] or "To get started" in text[at:])

        check(term.wait_until(120, composer),
              f"bare atomic opened the client and drew its composer: {term.text()[-4000:]}")
        # The composer takes input once the client has settled.
        time.sleep(3)
        term.pump()
        term.type(PROMPT.encode())
        time.sleep(0.3)
        term.type(b"\r")
        check(term.wait_until(90, lambda text: ANSWER in text[text.find(OPENING):]),
              f"the model's answer was drawn: {term.text()[-4000:]}")
        turn = [r for r in model.requests
                if PROMPT in json.dumps(r.get("input", []))
                and "Generate a concise, single-line task title" not in json.dumps(r)]
        check(turn and all(r.get("model") == "synthetic" for r in turn),
              f"the prompt reached the project's model: {[r.get('model') for r in model.requests]}")
        time.sleep(0.5)
        term.type(b"\x03")
        time.sleep(0.3)
        term.type(b"\x03")
        term.wait_until(60, lambda _: False)
        status = term.process.poll()
        text = term.text()
        check(status == 0, f"closing the client stopped atomic with 0, not {status}: {text[-4000:]}")
        check(CLOSED in text and "atomic serve: stopping;" in text,
              f"atomic said the client closed and the runtime stopped: {text[-4000:]}")
    finally:
        term.close()
    print("ok: bare atomic opened Codex's terminal client, which answered on the loopback model "
          "and closed with 0")


def windows(binary, project, env, scratch):
    """On a console of its own, bare atomic says the client does not open
    here, and serves with no client until stopped. A wrapper on a new
    console starts it there, its standard input and output the console's
    and its standard error a file."""
    log = scratch / "bare-atomic.stderr.txt"
    wrapper = ("import subprocess, sys\n"
               "with open(sys.argv[2], 'w', encoding='utf-8') as log:\n"
               "    sys.exit(subprocess.call([sys.argv[1]], stderr=log))\n")
    process = subprocess.Popen([sys.executable, "-c", wrapper, str(binary), str(log)],
                               cwd=project, env=env,
                               creationflags=subprocess.CREATE_NEW_CONSOLE)

    def said():
        try:
            return log.read_text(encoding="utf-8", errors="replace")
        except FileNotFoundError:
            return ""

    try:
        until = time.monotonic() + 120
        while time.monotonic() < until and process.poll() is None and SERVING not in said():
            time.sleep(0.2)
        text = said()
        check(SERVING in text, f"bare atomic served: {text}")
        check(NOT_ON_WINDOWS in text, f"bare atomic said the client does not open: {text}")
        check(OPENING not in text, f"bare atomic opened no client: {text}")
    finally:
        # The wrapper and bare atomic under it.
        subprocess.run(["taskkill", "/T", "/F", "/PID", str(process.pid)],
                       capture_output=True, check=False)
        process.wait(30)
    print("ok: bare atomic on a Windows console said the client does not open, and served")


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: release-client-smoke.py <atomic binary>", file=sys.stderr)
        return 2
    binary = Path(sys.argv[1]).resolve()
    if not binary.is_file():
        print(f"release-client-smoke: {binary} is not a file", file=sys.stderr)
        return 2
    scratch = Path.home() / f"atomic-client-smoke-{secrets.token_hex(6)}"
    scratch.mkdir()
    try:
        project = scratch / "project"
        for sub in [project, scratch / "home"]:
            sub.mkdir()
        (project / "atomic.yaml").write_text("atomic: 1\nname: notes\n")
        subprocess.run(["git", "init", "-q"], cwd=project, check=True,
                       env={**os.environ, "GIT_CONFIG_NOSYSTEM": "1"})
        with Model() as model:
            env = environment(scratch, model.url())
            if os.name == "nt":
                windows(binary, project, env, scratch)
            else:
                unix(binary, project, env, model)
    finally:
        shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
