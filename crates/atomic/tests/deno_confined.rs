// SPDX-License-Identifier: Apache-2.0

//! A script on the embedded Deno runtime, run through the exec backend's OS
//! sandbox, is held to its declaration even where Deno's own permissions are
//! widened past it: it reads neither the declared state directory nor
//! atomic's private state, writes only its scratch directory and reaches no
//! host. Deno's permissions are the second layer; this is the first.
//!
//! Needs bubblewrap and unprivileged user namespaces, so it runs with the
//! `sandbox-tests` feature; with the feature on, a sandbox that cannot start
//! fails the test.

#![cfg(all(target_os = "linux", feature = "sandbox-tests"))]

mod support;

use atomic_core::codex::{CodexPaths, ExecSandbox, StateGuard};
use atomic_core::deno::{Declaration, command, confined, run_command, run_confined};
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
  state: await attempt(() => Deno.readTextFile(@STATE@)),
  private: await attempt(() => Deno.readTextFile(@PRIVATE@)),
  connect: await attempt(async () => (await Deno.connect({ hostname: "127.0.0.1", port: @PORT@ })).close()),
}));
"#;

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
    for dir in ["project", "scratch", "state", "packages", "decoy", "bin"] {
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
    let quoted = |path: &Path| format!("{:?}", path.to_string_lossy());
    std::fs::write(
        root.join("project/main.ts"),
        SCRIPT
            .replace("@SCRATCH@", &quoted(&written))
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
    let mut script = command(&declaration, LIMIT).expect("command");
    script.program = PathBuf::from(env!("CARGO_BIN_EXE_atomic"));
    // Deno's own permissions, widened in the request alone: another state
    // directory in place of the declared one, both state directories
    // readable, and the listener reachable.
    let mut request: Value = serde_json::from_str(&script.args[1]).expect("request");
    request["declaration"]["state"] = json!(root.join("decoy"));
    request["declaration"]["inputs"] = json!([root.join("state"), root.join("home")]);
    request["declaration"]["network"] = json!([format!("127.0.0.1:{port}")]);
    script.args[1] = request.to_string();

    // Unconfined, the widened request reads and reaches all of it.
    let open = run_command(&script, b"", LIMIT).expect("runs unconfined");
    let open = answer(&open.stdout, &open.stderr);
    for reached in ["project", "scratch", "state", "private", "connect"] {
        assert_eq!(open[reached], "ok", "unconfined: {reached}: {open}");
    }
    std::fs::remove_file(&written).expect("written unconfined");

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
    let command = confined(&script, &declaration, b"", LIMIT, &[]).expect("confined command");
    let finished = run_confined(&backend, &command).expect("runs confined");
    assert_eq!(
        finished.code,
        0,
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    let held = answer(&finished.stdout, &finished.stderr);
    assert_eq!(held["project"], "ok", "{held}");
    assert_eq!(held["scratch"], "ok", "{held}");
    assert_eq!(
        std::fs::read_to_string(&written).expect("written in scratch"),
        "written"
    );
    // Refused by the kernel, not by Deno, whose refusals say NotCapable.
    let denied = "PermissionDenied: Permission denied (os error 13)";
    assert_eq!(held["state"], denied, "{held}");
    assert_eq!(held["private"], denied, "{held}");
    assert_eq!(
        held["connect"], "PermissionDenied: Operation not permitted (os error 1)",
        "{held}"
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&root);
}
