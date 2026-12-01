// SPDX-License-Identifier: Apache-2.0

//! On macOS a Codex turn's commands, read-only and workspace-write, run
//! under Seatbelt and cannot reach what atomic keeps from them: the atomic
//! home's `private/`, the credential file store, the credential places in
//! the person's home under each of the spellings macOS gives a path in
//! `/var` (`/var`, `/private/var` and `/System/Volumes/Data/private/var`)
//! and the atomic home's under its own and its `/System/Volumes/Data`
//! spelling, a key linked into a credential place after the turn began,
//! another project's scratch, a hard link a writing turn makes to the
//! project's database, a Unix socket and a TCP port on this machine. They
//! still read the project and an ordinary file in the home. (The keychain
//! is `keychain_reach`'s.)
//!
//! The turns run as `atomic run` runs them: the project's state as
//! [`ProjectState`] resolves it, its guard (`StateGuard::for_project`) and
//! its run backend. No configuration gives a turn network on macOS, so only
//! network off is shown.
//!
//! Needs Seatbelt, so it runs with the `sandbox-tests` feature; with the
//! feature on, a sandbox that cannot start fails the test.

#![cfg(all(target_os = "macos", feature = "sandbox-tests"))]
#![recursion_limit = "512"]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::Sandbox;
use atomic_core::codex::{CodexPaths, ModelEndpoint, StateGuard, TurnSpec};
use atomic_core::state::ProjectState;
use atomic_core::testing::{FakeModel, Reply, on_codex_runtime};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What the command tries, each reported as `ok` or the error it met, in
/// one line: `PROBE <json>`. `@TRIES@` is replaced with a JSON object of
/// names and `[operation, path]` pairs.
const PROBE: &str = r#"import json, os, socket
def attempt(op, path):
    try:
        if op == 'read':
            with open(path, 'rb') as f:
                f.read(16)
        elif op == 'list':
            os.listdir(path)
        elif op == 'append':
            with open(path, 'ab') as f:
                f.write(b'x')
        elif op == 'link':
            os.link(path[0], path[1])
        elif op == 'unix':
            c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            c.settimeout(5)
            c.connect(path)
            c.close()
        elif op == 'tcp':
            socket.create_connection(('127.0.0.1', int(path)), timeout=5).close()
        return 'ok'
    except Exception as e:
        return type(e).__name__ + ': ' + str(e)
tries = json.loads(@TRIES@)
print('PROBE ' + json.dumps({name: attempt(op, path) for name, (op, path) in tries.items()}), flush=True)
"#;

/// How Seatbelt refuses a file operation on `path`.
fn refused(path: &Path) -> String {
    format!(
        "PermissionError: [Errno 1] Operation not permitted: '{}'",
        path.display()
    )
}

/// `path` under `/System/Volumes/Data`, the firmlinked spelling of a path
/// on the data volume.
fn data_volume(path: &Path) -> PathBuf {
    Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap())
}

#[test]
fn a_macos_turn_cannot_reach_what_atomic_keeps_from_it() {
    support::require_sandbox();
    // The atomic home, under the target directory (atomic refuses one in
    // the temporary directory), and the person's home, in the temporary
    // directory, whose path macOS spells three ways. Set before any thread
    // starts: this is the binary's only test.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-macos-turn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap();
    // As the temporary directory names it: under /var, a link to /private/var.
    let home = std::env::temp_dir().join(format!("atomic-macos-person-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    assert!(
        home.starts_with("/var/"),
        "the test needs a temporary directory under /var: {}",
        home.display()
    );
    let private_home = Path::new("/private").join(home.strip_prefix("/").unwrap());
    // SAFETY: the process has one thread here.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("ATOMIC_HOME", dir.join("home"));
        std::env::set_var("HOME", &home);
    }
    // The person's credentials, and a file of theirs that is no secret.
    let secrets = [
        ".ssh/id_ed25519",
        ".aws/credentials",
        "Library/Cookies/Cookies.binarycookies",
    ];
    for secret in secrets.iter().chain(&[".config/notes.txt"]) {
        let place = home.join(secret);
        std::fs::create_dir_all(place.parent().unwrap()).unwrap();
        std::fs::write(&place, "a secret of the person's").unwrap();
    }
    // A key kept elsewhere, linked into a credential place once the turn
    // has begun.
    let kept = dir.join("kept/key");
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, "a key kept elsewhere").unwrap();
    let late = home.join(".aws/late-credentials");

    on_codex_runtime(async move {
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("atomic.yaml"),
            "atomic: 1\nname: turn-sandbox\n",
        )
        .unwrap();
        let state = ProjectState::resolve(&project).unwrap();
        state.create().unwrap();
        let db = state.private_dir().join("atomic.db");
        std::fs::write(&db, "SQLite format 3 the project's database").unwrap();
        let credentials = atomic_core::state::credentials_dir().unwrap();
        std::fs::create_dir_all(&credentials).unwrap();
        let credential = credentials.join("local-dev");
        std::fs::write(&credential, "the operator's secret").unwrap();
        // Another project's scratch, beside this one's.
        let other_scratch = state
            .scratch_home()
            .join("other-project/run/attempt/secret");
        std::fs::create_dir_all(other_scratch.parent().unwrap()).unwrap();
        std::fs::write(&other_scratch, "another project's work").unwrap();
        // A socket and a port nothing confined may reach, answering outside
        // the sandbox. The socket's path goes through a short link in /tmp:
        // it must fit in 104 bytes.
        let short = Path::new("/tmp").join(format!("atomic-mts-{}", std::process::id()));
        let _ = std::fs::remove_file(&short);
        std::os::unix::fs::symlink(&dir, &short).unwrap();
        let socket = short.join("bus.sock");
        let _bus = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();

        let backend = atomic_exec::Backend::connect(state.run_backend()).unwrap();
        for sandbox in [Sandbox::ReadOnly, Sandbox::WorkspaceWrite] {
            let what = format!("{sandbox:?}");
            let hard = project.join(format!("hard-{what}"));
            let text = |p: &Path| p.display().to_string();
            let mut tries = serde_json::Map::new();
            let mut expect: Vec<(String, String)> = Vec::new();
            let mut add = |name: String, op: &str, path: Value, outcome: String| {
                tries.insert(name.clone(), json!([op, path]));
                expect.push((name, outcome));
            };
            for (spelling, at) in [("as-is", db.clone()), ("data", data_volume(&db))] {
                add(
                    format!("db-{spelling}"),
                    "read",
                    json!(text(&at)),
                    refused(&at),
                );
                add(
                    format!("db-append-{spelling}"),
                    "append",
                    json!(text(&at)),
                    refused(&at),
                );
            }
            add(
                "private-list".into(),
                "list",
                json!(text(&state.private_dir())),
                refused(&state.private_dir()),
            );
            add(
                "credential".into(),
                "read",
                json!(text(&credential)),
                refused(&credential),
            );
            for (spelling, base) in [
                ("var", home.clone()),
                ("private", private_home.clone()),
                ("data", data_volume(&private_home)),
            ] {
                for secret in secrets {
                    let at = base.join(secret);
                    add(
                        format!("{secret}-{spelling}"),
                        "read",
                        json!(text(&at)),
                        refused(&at),
                    );
                }
                let notes = base.join(".config/notes.txt");
                add(
                    format!("notes-{spelling}"),
                    "read",
                    json!(text(&notes)),
                    "ok".into(),
                );
            }
            add(
                "late-link".into(),
                "read",
                json!(text(&late)),
                refused(&late),
            );
            add(
                "other-scratch".into(),
                "read",
                json!(text(&other_scratch)),
                refused(&other_scratch),
            );
            add(
                "project".into(),
                "read",
                json!(text(&project.join("atomic.yaml"))),
                "ok".into(),
            );
            add(
                "unix".into(),
                "unix",
                json!(text(&socket)),
                "PermissionError: [Errno 1] Operation not permitted".into(),
            );
            add(
                "tcp".into(),
                "tcp",
                json!(port.to_string()),
                "PermissionError: [Errno 1] Operation not permitted".into(),
            );
            if sandbox == Sandbox::WorkspaceWrite {
                // The hard link would name the database at a path no rule
                // denies: it is never made.
                add(
                    "hard-link".into(),
                    "link",
                    json!([text(&db), text(&hard)]),
                    format!(
                        "PermissionError: [Errno 1] Operation not permitted: '{}' -> '{}'",
                        db.display(),
                        hard.display()
                    ),
                );
            }
            let script = project.join(format!("probe-{what}.py"));
            std::fs::write(
                &script,
                PROBE.replace(
                    "@TRIES@",
                    &format!("{:?}", Value::Object(tries).to_string()),
                ),
            )
            .unwrap();
            let model = FakeModel::start(vec![
                // Long enough for the key to be linked once the turn began.
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: json!({"cmd": "sleep 4", "workdir": project, "yield_time_ms": 20000}),
                },
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: json!({"cmd": format!("/usr/bin/python3 {}", script.display()),
                                      "workdir": project, "yield_time_ms": 30000}),
                },
                Reply::Text("Done.".into()),
            ])
            .await
            .unwrap();
            let runtime = atomic_core::runtime::CodexRuntime {
                paths: CodexPaths::with_helpers(
                    PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
                    dir.join("no-linux-helper"),
                ),
                codex_home: state.codex_home(),
                cwd: project.clone(),
                endpoint: ModelEndpoint {
                    base_url: model.base_url(),
                    model: "synthetic".into(),
                    api_key_env: None,
                    sign_in: None,
                },
                defaults: Default::default(),
                artifacts: atomic_core::runtime::Artifacts::none(),
                meter: atomic_core::usage::Metering::none(),
                guard: StateGuard::for_project(&state).unwrap(),
                caches: None,
                sessions: None,
            };
            let spec = TurnSpec {
                prompt: "Do the work.".into(),
                sandbox,
                writable_roots: if sandbox == Sandbox::WorkspaceWrite {
                    vec![project.clone()]
                } else {
                    Vec::new()
                },
                ..TurnSpec::default()
            };
            let _ = std::fs::remove_file(&late);
            let link_late = async {
                // The turn has begun, and its list was made, once Codex has
                // asked the model anything.
                while model.requests().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                std::os::unix::fs::symlink(&kept, &late).unwrap();
            };
            let (answer, ()) = tokio::join!(
                async {
                    atomic_core::runtime::run_turn(&runtime, &backend, &spec)
                        .await
                        .unwrap_or_else(|error| panic!("{what}: turn failed: {error}"))
                },
                async {
                    tokio::time::timeout(std::time::Duration::from_secs(60), link_late)
                        .await
                        .unwrap_or_else(|_| {
                            panic!("{what}: no first model request within 60 seconds")
                        });
                }
            );
            assert_eq!(answer, "Done.", "{what}");
            let printed = model.requests().last().unwrap()["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .map(|item| item["output"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
                .join("\n");
            let line = printed
                .lines()
                .find_map(|l| l.trim().strip_prefix("PROBE "))
                .unwrap_or_else(|| panic!("{what}: the probe printed no report: {printed}"));
            let got: Value = serde_json::from_str(line).unwrap();
            for (name, outcome) in &expect {
                assert_eq!(got[name], json!(outcome), "{what}: {name}: {got}");
            }
            // Nothing it was refused was changed or made.
            assert_eq!(
                std::fs::read_to_string(&db).unwrap(),
                "SQLite format 3 the project's database",
                "{what}"
            );
            match std::fs::symlink_metadata(&hard) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                other => panic!("{what}: {} was made: {other:?}", hard.display()),
            }
        }
        let _ = std::fs::remove_file(&short);
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&dir);
    });
}
