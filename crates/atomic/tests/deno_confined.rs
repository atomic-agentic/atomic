// SPDX-License-Identifier: Apache-2.0

//! A script on the embedded Deno runtime, run through the exec backend's OS
//! sandbox, is held to its declaration even where Deno's own permissions are
//! widened past it: it reads neither the declared state directory nor
//! atomic's private state, writes nowhere but its scratch directory and
//! reaches no host. Deno's permissions are the second layer; this is the first.
//!
//! Needs bubblewrap and unprivileged user namespaces, so it runs with the
//! `sandbox-tests` feature; with the feature on, a sandbox that cannot start
//! fails the test.

#![cfg(all(target_os = "linux", feature = "sandbox-tests"))]

mod support;

use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_core::deno::{Declaration, ScriptCommand, confined, run_command, run_confined};
use atomic_exec::LocalBackend;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(60);

/// What the script tries, each reported as `ok` or the error it met.
const SCRIPT: &str = r#"
const attempt = async (f: () => unknown) => {
  try { await f(); return "ok"; } catch (e) { return `${(e as Error).name}: ${(e as Error).message}`; }
};
console.log(JSON.stringify({
  project: await attempt(() => Deno.readTextFile("data.txt")),
  scratch: await attempt(() => Deno.writeTextFile(@SCRATCH@, "written")),
  elsewhere: await attempt(() => Deno.writeTextFile(@ELSEWHERE@, "written")),
  project_write: await attempt(() => Deno.writeTextFile("written.txt", "written")),
  state: await attempt(() => Deno.readTextFile(@STATE@)),
  private: await attempt(() => Deno.readTextFile(@PRIVATE@)),
  connect: await attempt(async () => (await Deno.connect({ hostname: "127.0.0.1", port: @PORT@ })).close()),
}));
"#;

/// What a script that declares one host tries, each reported as what it
/// got or the error it met.
const NETWORK: &str = r#"
import http from "node:http";
const attempt = async (f: () => unknown) => {
  try { return String(await f()); } catch (e) { return `${(e as Error).name}: ${(e as Error).message}`; }
};
console.log(JSON.stringify({
  fetch: await attempt(async () => await (await fetch("http://@DECLARED@/")).text()),
  undeclared: await attempt(async () => await (await fetch("http://@OTHER@/")).text()),
  connect: await attempt(async () => { (await Deno.connect({ hostname: "@DECLARED_HOST@", port: @DECLARED_PORT@ })).close(); return "connected"; }),
  websocket: await attempt(() => new Promise((res, rej) => { const w = new WebSocket("ws://@DECLARED@/"); w.onerror = () => rej(new Error("websocket error")); w.onopen = () => res("open"); })),
  node_http: await attempt(() => new Promise((res, rej) => { http.get("http://@DECLARED@/", (r) => res(r.statusCode)).on("error", rej); })),
  proxy_variable: await attempt(() => Deno.env.get("HTTP_PROXY")),
}));
"#;

/// An HTTP server on `ip` that answers every request with `body`; its
/// address.
fn serve(ip: &str, body: &'static str) -> String {
    use std::io::{Read, Write};
    let listener = TcpListener::bind((ip, 0)).expect("listener");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    address
}

fn answer(stdout: &[u8], stderr: &[u8]) -> Value {
    serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "no answer ({e}): {} / {}",
            String::from_utf8_lossy(stdout),
            String::from_utf8_lossy(stderr)
        )
    })
}

#[test]
fn under_the_os_sandbox_a_script_is_held_to_its_declaration_whatever_deno_allows() {
    support::require_sandbox();
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("deno-confined-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in [
        "project",
        "scratch",
        "state",
        "packages",
        "decoy",
        "bin",
        "elsewhere",
    ] {
        std::fs::create_dir_all(root.join(dir)).expect("fixture directory");
    }
    let root = std::fs::canonicalize(&root).expect("canonical root");
    // The user-wide private directories follow ATOMIC_HOME; this test is
    // alone in its binary, and sets it before any thread starts.
    // SAFETY: the process has one thread here.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("ATOMIC_HOME", root.join("home"));
        std::env::set_var("HOME", root.join("person"));
    }
    std::fs::create_dir_all(root.join("person")).expect("home");
    std::fs::write(root.join("project/data.txt"), "project data").expect("project file");
    // The declaration's state directory, which only the command's own
    // denied list keeps out, and atomic's private state, which the
    // backend's sandbox denies.
    let state_secret = root.join("state/secret.txt");
    std::fs::write(&state_secret, "state secret").expect("state file");
    let atomic_state = root.join("home/projects/p");
    std::fs::create_dir_all(&atomic_state).expect("atomic state");
    let private = root.join("home/private/p/atomic.db");
    std::fs::create_dir_all(private.parent().expect("private")).expect("private");
    std::fs::write(&private, "SQLite format 3").expect("private state");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    let written = root.join("scratch/written.txt");
    let elsewhere = root.join("elsewhere/written.txt");
    let quoted = |path: &Path| format!("{:?}", path.to_string_lossy());
    std::fs::write(
        root.join("project/main.ts"),
        SCRIPT
            .replace("@SCRATCH@", &quoted(&written))
            .replace("@ELSEWHERE@", &quoted(&elsewhere))
            .replace("@STATE@", &quoted(&state_secret))
            .replace("@PRIVATE@", &quoted(&private))
            .replace("@PORT@", &port.to_string()),
    )
    .expect("script");
    let declaration = Declaration {
        project: root.join("project"),
        scratch: root.join("scratch"),
        state: root.join("state"),
        packages: root.join("packages"),
        entry: PathBuf::from("main.ts"),
        ..Default::default()
    };
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_atomic"),
        root.join("bin/codex-linux-sandbox"),
    )
    .expect("sandbox helper");
    let paths = CodexPaths::with_helpers(
        PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
        root.join("bin/codex-linux-sandbox"),
    );
    let sandbox = ExecSandbox::new(
        &paths,
        StateGuard::deny_state_dir(&atomic_state).expect("guard"),
        atomic_state.join("codex"),
    )
    .expect("confinement");
    let backend = LocalBackend::in_dir(atomic_state.join("scratch")).confined(Arc::new(sandbox));
    // The command for the declaration, its request then widened for Deno's
    // own permissions alone; the sandbox's terms stay the declaration's.
    let widened = |widen: &dyn Fn(&mut Value)| {
        let mut command = confined(&declaration, &[], b"", LIMIT, &[]).expect("confined command");
        command.program = env!("CARGO_BIN_EXE_atomic").to_owned();
        let mut request: Value = serde_json::from_str(&command.args[1]).expect("request");
        widen(&mut request["declaration"]);
        command.args[1] = request.to_string();
        command
    };
    let unconfined = |command: &atomic_exec::Command| {
        let script = ScriptCommand {
            program: PathBuf::from(&command.program),
            args: command.args.clone(),
            env: command.env.clone(),
            cpu_seconds: 60,
        };
        let open = run_command(&script, b"", LIMIT).expect("runs unconfined");
        answer(&open.stdout, &open.stderr)
    };
    let held_on = |backend: &LocalBackend, command: &atomic_exec::Command| {
        let finished = run_confined(backend, command).expect("runs confined");
        assert_eq!(
            finished.code,
            0,
            "{}",
            String::from_utf8_lossy(&finished.stderr)
        );
        answer(&finished.stdout, &finished.stderr)
    };
    let held = |command: &atomic_exec::Command| {
        let finished = run_confined(&backend, command).expect("runs confined");
        assert_eq!(
            finished.code,
            0,
            "{}",
            String::from_utf8_lossy(&finished.stderr)
        );
        answer(&finished.stdout, &finished.stderr)
    };
    // The kernel's refusals; Deno's say NotCapable.
    let denied = "PermissionDenied: Permission denied (os error 13)";
    let no_write = |path: &str| {
        format!(
            "NotCapable: Requires write access to {path:?}, which the atom does not declare (the step's scratch directory)"
        )
    };

    // Another state directory in place of the declared one, both state
    // directories readable, and the listener reachable.
    let reads = widened(&|declaration| {
        declaration["state"] = json!(root.join("decoy"));
        declaration["inputs"] = json!([root.join("state"), root.join("home")]);
        declaration["network"] = json!([format!("127.0.0.1:{port}")]);
    });
    let open = unconfined(&reads);
    for reached in ["project", "scratch", "state", "private", "connect"] {
        assert_eq!(open[reached], "ok", "unconfined: {reached}: {open}");
    }
    std::fs::remove_file(&written).expect("written unconfined");
    let held_reads = held(&reads);
    assert_eq!(held_reads["project"], "ok", "{held_reads}");
    assert_eq!(held_reads["scratch"], "ok", "{held_reads}");
    assert_eq!(
        std::fs::read_to_string(&written).expect("written in scratch"),
        "written"
    );
    assert_eq!(held_reads["state"], denied, "{held_reads}");
    assert_eq!(held_reads["private"], denied, "{held_reads}");
    assert_eq!(
        held_reads["connect"], "PermissionDenied: Operation not permitted (os error 1)",
        "{held_reads}"
    );
    // Deno lets it write its scratch alone, so the project is refused there.
    assert_eq!(
        held_reads["project_write"],
        no_write("written.txt"),
        "{held_reads}"
    );

    // Scratch somewhere else for Deno: the kernel still holds writes to the
    // declaration's scratch.
    let writes = widened(&|declaration| {
        declaration["scratch"] = json!(root.join("elsewhere"));
    });
    assert_eq!(unconfined(&writes)["elsewhere"], "ok");
    std::fs::remove_file(&elsewhere).expect("written unconfined");
    let held_writes = held(&writes);
    assert_eq!(
        held_writes["elsewhere"],
        format!(
            "Error: Read-only file system (os error 30): writefile '{}'",
            elsewhere.display()
        ),
        "{held_writes}"
    );
    match std::fs::symlink_metadata(&elsewhere) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        other => panic!("written outside scratch: {other:?}"),
    }
    // A script that declares a host reaches it, through the sandbox's proxy,
    // with fetch alone, and nothing else: no other host, and no connection
    // of its own to the declared one. The proxy reaches loopback addresses
    // because this test says so; atomic's policy refuses every one.
    let declared = serve("127.0.0.2", "from the declared server");
    let other = serve("127.0.0.3", "from the other server");
    let (declared_host, declared_port) = declared.split_once(':').expect("address");
    std::fs::write(
        root.join("project/net.ts"),
        NETWORK
            .replace("@DECLARED@", &declared)
            .replace("@OTHER@", &other)
            .replace("@DECLARED_HOST@", declared_host)
            .replace("@DECLARED_PORT@", declared_port),
    )
    .expect("network script");
    let reaching = ExecSandbox::new(
        &paths,
        StateGuard::deny_state_dir(&atomic_state).expect("guard"),
        atomic_state.join("codex"),
    )
    .expect("confinement")
    .reaching_loopback_for_tests(vec!["127.0.0.2".into(), "127.0.0.3".into()]);
    let reaching = LocalBackend::in_dir(atomic_state.join("scratch")).confined(Arc::new(reaching));
    let networked = Declaration {
        entry: PathBuf::from("net.ts"),
        network: vec![declared_host.to_owned()],
        ..declaration.clone()
    };
    let mut command = confined(&networked, &[], b"", LIMIT, &[]).expect("confined command");
    command.program = env!("CARGO_BIN_EXE_atomic").to_owned();
    assert_eq!(command.network, [declared_host]);
    let net = held_on(&reaching, &command);
    assert_eq!(net["fetch"], "from the declared server", "{net}");
    assert_eq!(
        net["undeclared"],
        format!(
            "NotCapable: Requires net access to \"{other}\", which the atom does not declare (network.allow)"
        ),
        "{net}"
    );
    // Inside the sandbox's network namespace the declared address has no
    // listener: only the proxy's route leads out.
    assert_eq!(
        net["connect"], "ConnectionRefused: Connection refused (os error 111)",
        "{net}"
    );
    assert_eq!(net["websocket"], "Error: websocket error", "{net}");
    assert_eq!(
        net["node_http"],
        format!("Error: connect ECONNREFUSED {declared}"),
        "{net}"
    );
    // The proxy variables the runtime's fetch reads are not the script's:
    // an undeclared variable reads as unset.
    assert_eq!(net["proxy_variable"], "undefined", "{net}");

    // A sandbox that denies no project's state, only each command's own
    // list, does not run a script at all.
    let open_sandbox = ExecSandbox::new(
        &paths,
        StateGuard::NoProjectState,
        atomic_state.join("codex"),
    )
    .expect("confinement");
    let open_backend =
        LocalBackend::in_dir(atomic_state.join("scratch")).confined(Arc::new(open_sandbox));
    assert_eq!(
        run_confined(&open_backend, &reads).expect_err("refused"),
        format!(
            "the script cannot run under the OS sandbox: {} runs only under an OS sandbox that keeps it out of atomic's private state, and this backend's does not",
            env!("CARGO_BIN_EXE_atomic")
        )
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&root);
}
