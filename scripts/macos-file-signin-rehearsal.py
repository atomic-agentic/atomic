#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Historical signed archive rehearsal on an empty, disposable GitHub-hosted Mac."""
import base64
import hashlib
import json
import os
from pathlib import Path
import secrets
import shlex
import subprocess
import tarfile
import tempfile

if (os.environ.get("GITHUB_ACTIONS"), os.environ.get("RUNNER_OS"),
    os.environ.get("RUNNER_ENVIRONMENT")) != ("true", "macOS", "github-hosted"):
    raise SystemExit("requires a disposable GitHub-hosted macOS runner")

def jwt_part(data):
    return base64.urlsafe_b64encode(json.dumps(data).encode()).decode().rstrip("=")

def seed(path):
    # Same unrevocable synthetic identity as model_auth/fixture.rs. No issuer
    # credential or usable access/refresh token is present.
    claims = {"email": "dev@example.invalid", "https://api.openai.com/auth": {
        "chatgpt_plan_type": "plus", "chatgpt_account_id": "account-1", "chatgpt_user_id": "user-1"}}
    token = ".".join([jwt_part({"alg":"none","typ":"JWT"}), jwt_part(claims), "sig"])
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.write_text(json.dumps({"auth_mode":"chatgpt", "OPENAI_API_KEY":None, "tokens":{
        "id_token":token, "access_token":"", "refresh_token":"", "account_id":"account-1",
        "oauth_provenance":{"issuer":"http://127.0.0.1:9","client_id":"synthetic"}},
        "last_refresh":"2099-01-01T00:00:00Z"}))
    path.chmod(0o600)

with tempfile.TemporaryDirectory(prefix="atomic synthetic login ", dir=Path.home()) as top:
    scratch = Path(top)
    home = scratch / "home"
    home.mkdir()
    state = scratch / "atomic-state"
    # Security.framework loads its user preferences from the runner account.
    # All Atomic/Codex files still live beneath this unique fixture root.
    env = {"HOME":str(Path.home()), "ATOMIC_HOME":str(state), "CODEX_HOME":str(home/"codex"),
           "XDG_CONFIG_HOME":str(scratch/"config"), "XDG_DATA_HOME":str(scratch/"data"),
           "PATH":"/usr/bin:/bin:/usr/sbin:/sbin", "ATOMIC_CREDENTIAL_STORE":"file",
           "ATOMIC_DETECT_OLLAMA_ADDR":"127.0.0.1:9","NO_PROXY":"127.0.0.1,localhost"}
    project = scratch / "project"
    project.mkdir()
    (project / "atomic.yaml").write_text("atomic: 1\nname: synthetic-auth\n")
    dist = Path(os.environ["RUNNER_TEMP"]) / "atomic-aarch64-apple-darwin"
    archive, = dist.glob("*.tar.gz")
    with tarfile.open(archive) as bundle:
        bundle.extractall(scratch, filter="data")
    binary = scratch / archive.name.removesuffix(".tar.gz") / "atomic"
    sbom, = dist.glob("*.cdx.json")
    app, = [c for c in json.loads(sbom.read_bytes())["metadata"]["component"]["components"]
            if c["name"]=="atomic" and c["type"]=="application"]
    assert {"alg":"SHA-256","content":hashlib.sha256(binary.read_bytes()).hexdigest()} in app["hashes"]
    keychain = Path.home()/"Library/Keychains"/f"atomic-synthetic-{secrets.token_hex(10)}.keychain-db"
    def security(*args):
        return subprocess.run(["/usr/bin/security", *args], env=env, capture_output=True,
                              text=True, check=True, timeout=30).stdout
    password = secrets.token_hex(24)
    security("create-keychain", "-p", password, str(keychain))
    try:
        security("default-keychain", "-d", "user", "-s", str(keychain))
        security("unlock-keychain", "-p", password, str(keychain))
        security("list-keychains", "-d", "user", "-s", str(keychain))
        for selector in ("list-keychains","default-keychain"):
            selected = [Path(p) for p in shlex.split(security(selector,"-d","user"))]
            if len(selected) != 1 or not selected[0].exists() or not selected[0].samefile(keychain):
                raise RuntimeError(f"isolated {selector} guard: {len(selected)} entries {[p.name for p in selected]}")
        print("Verified isolated runner user search list and default keychain", flush=True)
        def atomic(*args, store="file"):
            return subprocess.run([binary, *args], cwd=project, env={**env,"ATOMIC_CREDENTIAL_STORE":store},
                                  stdin=subprocess.DEVNULL,capture_output=True,text=True,timeout=60)
        result = atomic("model","status")
        assert result.returncode != 0 and "no one is signed in" in result.stdout+result.stderr
        assert not state.exists()
        print("Virgin status reported signed out without creating state", flush=True)
        path = state/"credentials/codex-auth/auth.json"
        for store in ("file","keyring"):
            seed(path)
            status = atomic("model","status")
            assert status.returncode == 0 and "d***@example.invalid (Plus plan)" in status.stdout
            assert "dev@example" not in status.stdout+status.stderr
            status = atomic("--json","model","status")
            assert status.returncode == 0
            answer = json.loads(status.stdout)
            assert answer["signed_in"] and answer["account"]["store"]=="the credential file store"
            assert answer["account"]["email"]=="d***@example.invalid" and answer["account"]["mode"]=="chatgpt"
            assert "dev@example" not in status.stdout+status.stderr
            signed_out = atomic("--json","model","logout",store=store)
            assert signed_out.returncode == 0
            result = json.loads(signed_out.stdout)
            assert result["signed_out"] is True and result["file"] is True
            assert result["keyring"] is False and result["keyring_error"] is None
            assert not path.exists()
            assert atomic("model","status").returncode != 0
            print(f"Synthetic file status was masked; {store}-selected logout removed the file and reported the isolated keychain empty", flush=True)
    finally:
        security("delete-keychain", str(keychain))
