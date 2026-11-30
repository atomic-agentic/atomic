// SPDX-License-Identifier: Apache-2.0

//! A command an atom runs cannot reach the app-server its turn runs on.
//!
//! atomic hosts Codex's app-server on a Unix socket: links in the project's
//! state directory, the server's own name and the project's `app-server.sock`,
//! to the real socket in `/tmp/codex-daemon-<uid>/` (whatever
//! `TMPDIR` says), which Codex's sandbox masks with an empty directory no
//! one may search. A command in that sandbox, which could otherwise
//! start or steer threads, or answer their approvals, as any same-user client
//! can, connects to none of them:
//! it cannot even look the socket up, and with the network off, as here,
//! Codex's filter refuses every connection besides.
//! Needs Codex's Linux sandbox (the `sandbox-tests` feature, under
//! `scripts/dev.sh` with `ATOMIC_DEV_SANDBOX=on`).

#![cfg(all(target_os = "linux", feature = "sandbox-tests"))]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::Sandbox;
use atomic_core::codex::{CodexPaths, ModelEndpoint, PrivateState, StateGuard, TurnSpec};
use atomic_core::testing::{FakeModel, Reply, on_codex_runtime, stock};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Says, for each path given, whether the command can see what it names (a
/// lookup by path, which the mask decides) and whether it connected to it,
/// reached from the path's own directory so that no path is too long for a
/// socket address.
const PROBE: &str = "import os, socket, sys
for path in sys.argv[1:]:
    try:
        os.stat(path)
        print('seen', path)
    except OSError as e:
        print('unseen', path, e.errno)
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        os.chdir(os.path.dirname(path))
        s.connect(os.path.basename(path))
        print('connected', path)
    except OSError as e:
        print('refused', path, e.errno)
";

#[test]
fn a_sandboxed_command_cannot_connect_to_the_app_server_socket() {
    support::require_sandbox();
    on_codex_runtime(async {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("atomic-app-server-socket-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["project", "state/codex", "state/private", "bin"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let dir = std::fs::canonicalize(dir).unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_atomic"),
            dir.join("bin/codex-linux-sandbox"),
        )
        .unwrap();
        let project = dir.join("project");
        std::fs::write(project.join("probe.py"), PROBE).unwrap();
        let seen = project.join("seen.txt");
        // The command, once the paths are known; until then, a plain answer.
        let command: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let model = FakeModel::respond({
            let command = Arc::clone(&command);
            move |request| {
                let asked = request.to_string();
                match command.lock().unwrap().clone() {
                    Some(_) if asked.contains("function_call_output") => {
                        Reply::Text("Done.".into())
                    }
                    Some(cmd) => Reply::Tool {
                        name: "exec_command".into(),
                        arguments: json!({"cmd": cmd, "yield_time_ms": 20000}),
                    },
                    None => Reply::Text("Ready.".into()),
                }
            }
        })
        .await
        .unwrap();
        let state = dir.join("state");
        let runtime = atomic_core::runtime::CodexRuntime {
            paths: CodexPaths::with_helpers(
                PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
                dir.join("bin/codex-linux-sandbox"),
            ),
            codex_home: state.join("codex"),
            cwd: project.clone(),
            endpoint: ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: atomic_core::runtime::Artifacts::none(),
            caches: None,
            meter: atomic_core::usage::Metering::none(),
            guard: StateGuard::Deny(PrivateState {
                state_dir: state.clone(),
                private: state.join("private"),
                also: Vec::new(),
            }),
        };
        let exec = atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(
            dir.join("scratch-root"),
        ))
        .unwrap();
        let turn = |prompt: &str| TurnSpec {
            prompt: prompt.into(),
            sandbox: Sandbox::WorkspaceWrite,
            ..TurnSpec::default()
        };
        // This process names its server by the project's link, as the
        // holder of the execution lock does.
        atomic_core::codex::advertise_app_server(&state);
        // The first turn starts the server.
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &turn("Start."))
            .await
            .unwrap();
        assert_eq!(answer, "Ready.");
        let advertised: Vec<PathBuf> = std::fs::read_dir(&state)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("app-server-") && n.ends_with(".sock"))
            })
            .collect();
        assert_eq!(advertised.len(), 1, "{advertised:?}");
        let advertised = advertised[0].clone();
        let real = state.join(std::fs::read_link(&advertised).unwrap());
        // The project's own name for it leads to the same socket.
        let named = state.join(atomic_core::codex::APP_SERVER_LINK);
        assert_eq!(state.join(std::fs::read_link(&named).unwrap()), real);
        // Where Codex keeps it: in the canonical `/tmp`, not `TMPDIR`.
        // SAFETY: geteuid takes no arguments, touches no memory and cannot fail.
        #[allow(unsafe_code)]
        let euid = unsafe { libc::geteuid() };
        let sockets = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("codex-daemon-{euid}"));
        assert!(
            real.parent() == Some(sockets.as_path()),
            "{}",
            real.display()
        );
        // Outside the sandbox the socket leads to the server.
        std::os::unix::net::UnixStream::connect(&real)
            .unwrap_or_else(|e| panic!("{} outside the sandbox: {e}", real.display()));
        *command.lock().unwrap() = Some(format!(
            "python3 probe.py {} {} {} > {} 2>&1",
            advertised.display(),
            named.display(),
            real.display(),
            seen.display()
        ));
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &turn("Probe."))
            .await
            .unwrap();
        assert_eq!(answer, "Done.");
        let output = std::fs::read_to_string(&seen).expect("the command ran");
        // The mask: through the link or by its own path, the socket is in a
        // directory the command may not search.
        for path in [&advertised, &named, &real] {
            let unseen = format!("unseen {} {}", path.display(), libc::EACCES);
            assert!(output.contains(&unseen), "{unseen}: {output}");
        }
        // Entering that directory is refused the same way, and with the
        // network off Codex's filter refuses every connection besides.
        let entered = format!("refused {} {}", real.display(), libc::EACCES);
        assert!(output.contains(&entered), "{entered}: {output}");
        for link in [&advertised, &named] {
            let connected = format!("refused {} {}", link.display(), libc::EPERM);
            assert!(output.contains(&connected), "{connected}: {output}");
        }
        assert!(
            !output
                .lines()
                .any(|l| l.starts_with("seen ") || l.starts_with("connected ")),
            "{output}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A project for an attended turn under Codex's real Linux sandbox, on
/// `model`: its directory, its state directory, and its runtime.
fn sandboxed(
    tag: &str,
    model: &FakeModel,
) -> (PathBuf, PathBuf, atomic_core::runtime::CodexRuntime) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-attended-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["project", "state/codex", "state/private", "bin"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let dir = std::fs::canonicalize(dir).unwrap();
    std::os::unix::fs::symlink(
        env!("CARGO_BIN_EXE_atomic"),
        dir.join("bin/codex-linux-sandbox"),
    )
    .unwrap();
    let state = dir.join("state");
    let runtime = atomic_core::runtime::CodexRuntime {
        paths: CodexPaths::with_helpers(
            PathBuf::from(env!("CARGO_BIN_EXE_atomic")),
            dir.join("bin/codex-linux-sandbox"),
        ),
        codex_home: state.join("codex"),
        cwd: dir.join("project"),
        endpoint: ModelEndpoint {
            base_url: model.base_url(),
            model: "synthetic".into(),
            api_key_env: None,
            sign_in: None,
        },
        defaults: Default::default(),
        artifacts: atomic_core::runtime::Artifacts::none(),
        caches: None,
        meter: atomic_core::usage::Metering::none(),
        guard: StateGuard::Deny(PrivateState {
            state_dir: state.clone(),
            private: state.join("private"),
            also: Vec::new(),
        }),
    };
    atomic_core::codex::advertise_app_server(&state);
    (dir, state, runtime)
}

/// A model that calls `exec_command` with `arguments`, then answers
/// `Done.` once it has the command's outcome.
async fn caller_of(arguments: serde_json::Value) -> FakeModel {
    FakeModel::respond(move |request| {
        if request.to_string().contains("function_call_output") {
            Reply::Text("Done.".into())
        } else {
            Reply::Tool {
                name: "exec_command".into(),
                arguments: arguments.clone(),
            }
        }
    })
    .await
    .unwrap()
}

/// An attended, workspace-write turn named `name` on `runtime`, as its own
/// task.
fn attended(
    runtime: atomic_core::runtime::CodexRuntime,
    dir: &Path,
    name: &str,
) -> tokio::task::JoinHandle<Result<String, String>> {
    let exec =
        atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(dir.join("scratch-root")))
            .unwrap();
    let spec = TurnSpec {
        prompt: "Run it.".into(),
        sandbox: Sandbox::WorkspaceWrite,
        approvals: atomic_core::Approvals::Attended,
        thread_name: Some(name.into()),
        ..TurnSpec::default()
    };
    tokio::spawn(async move {
        atomic_core::runtime::run_turn(&runtime, &exec, &spec)
            .await
            .map_err(|e| e.to_string())
    })
}

/// The outcome of the first tool call that reached `model`.
fn call_outcome(model: &FakeModel) -> String {
    model
        .requests()
        .iter()
        .map(serde_json::Value::to_string)
        .find(|r| r.contains("function_call_output"))
        .expect("the call's outcome reached the model")
}

/// A command a person approves from a stock client runs, in the atom's
/// sandbox: it writes its workspace and nothing outside it.
#[test]
fn an_approved_command_runs_in_the_atoms_sandbox() {
    support::require_sandbox();
    on_codex_runtime(async {
        let outside = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("atomic-outside-approved-{}", std::process::id()));
        let _ = std::fs::remove_file(&outside);
        let cmd = format!("touch inside.txt && touch {}", outside.display());
        let model = caller_of(json!({"cmd": cmd, "yield_time_ms": 20000})).await;
        let (dir, state, runtime) = sandboxed("approved", &model);
        let turn = attended(runtime, &dir, "check · approved");
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        stock::wait_for(&link).await;
        let mut client = stock::StockClient::attach(&link).await;
        client.follow("check · approved").await;
        let approval = client
            .next_approval(std::time::Duration::from_secs(60))
            .await
            .expect("no approval reached the stock client within a minute");
        client
            .answer(&approval, json!({ "decision": "accept" }))
            .await;
        assert_eq!(turn.await.unwrap(), Ok("Done.".to_owned()));
        let outcome = call_outcome(&model);
        assert!(outcome.contains("Read-only file system"), "{outcome}");
        assert!(dir.join("project/inside.txt").exists(), "{outcome}");
        assert!(
            !outside.exists(),
            "an approved command wrote outside its sandbox"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A command whose call asks to run outside the sandbox is refused by
/// atomic before anyone is asked, under the real sandbox as without it: it
/// never runs, and writes nothing outside.
#[test]
fn an_escalated_command_is_refused_under_the_real_sandbox() {
    support::require_sandbox();
    on_codex_runtime(async {
        let outside = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("atomic-outside-escalated-{}", std::process::id()));
        let _ = std::fs::remove_file(&outside);
        let model = caller_of(json!({
            "cmd": format!("touch {}", outside.display()),
            "yield_time_ms": 20000,
            "sandbox_permissions": "require_escalated",
            "justification": "Allow it?",
        }))
        .await;
        let (dir, _, runtime) = sandboxed("escalated", &model);
        let turn = attended(runtime, &dir, "check · escalated");
        assert_eq!(turn.await.unwrap(), Ok("Done.".to_owned()));
        let outcome = call_outcome(&model);
        assert!(outcome.contains("out of its sandbox"), "{outcome}");
        assert!(!outside.exists(), "an escalated command ran");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A patch adding `path`, run as a command, which Codex applies as a file
/// change.
fn patch_adding(path: &str) -> String {
    format!("apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: {path}\n+hi\n*** End Patch\nEOF\n")
}

/// Under the real sandbox, an attended atom's file change is refused before
/// anyone is asked, inside its workspace or out, and never written: Codex
/// asks for every patch under `untrusted`, and applies an approved one
/// outside the sandbox. A change to the Codex home's `config.toml`, which
/// atomic creates empty, leaves it empty.
#[test]
fn an_attended_atoms_file_change_is_refused_and_never_written() {
    support::require_sandbox();
    on_codex_runtime(async {
        let outside = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("atomic-outside-patch-{}", std::process::id()));
        let _ = std::fs::remove_file(&outside);
        for (tag, path) in [
            ("patch-inside", None),
            ("patch-outside", Some(outside.clone())),
            ("patch-codex-config", Some(PathBuf::from("CODEX_CONFIG"))),
        ] {
            // The paths are known once the project is: a model that waits
            // for its command.
            let command: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
            let model = FakeModel::respond({
                let command = Arc::clone(&command);
                move |request| {
                    if request.to_string().contains("function_call_output") {
                        Reply::Text("Done.".into())
                    } else {
                        Reply::Tool {
                            name: "exec_command".into(),
                            arguments: json!({
                                "cmd": command.lock().unwrap().clone().unwrap(),
                                "yield_time_ms": 20000,
                            }),
                        }
                    }
                }
            })
            .await
            .unwrap();
            let (dir, state, runtime) = sandboxed(tag, &model);
            let target = match &path {
                None => dir.join("project/inside.txt"),
                Some(p) if p == Path::new("CODEX_CONFIG") => state.join("codex/config.toml"),
                Some(p) => p.clone(),
            };
            *command.lock().unwrap() = Some(patch_adding(&target.display().to_string()));
            let name = format!("check · {tag}");
            let turn = attended(runtime, &dir, &name);
            let link = state.join(atomic_core::codex::APP_SERVER_LINK);
            stock::wait_for(&link).await;
            let mut client = stock::StockClient::attach(&link).await;
            client.follow(&name).await;
            assert_eq!(turn.await.unwrap(), Ok("Done.".to_owned()), "{tag}");
            let outcome = call_outcome(&model);
            assert!(
                outcome.contains("approvals cover commands only"),
                "{tag}: {outcome}"
            );
            assert!(
                client
                    .next_approval(std::time::Duration::ZERO)
                    .await
                    .is_none(),
                "{tag}: a client was asked"
            );
            // Nothing written: no file, or atomic's own empty config.toml.
            let left = if tag == "patch-codex-config" {
                Some(String::new())
            } else {
                None
            };
            assert_eq!(
                std::fs::read_to_string(&target).ok(),
                left,
                "{tag}: {}",
                target.display()
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(
            !outside.exists(),
            "a change outside the workspace was written"
        );
    });
}

/// What the model is asked, in a thread a stock client starts, to read.
const KEYLESS_PROMPT: &str = "Read the three files.";

/// A call of the shell tool `request` offers, running `cmd`.
fn shell_call(request: &serde_json::Value, cmd: &str) -> Reply {
    let mut names = Vec::new();
    for tool in request["tools"].as_array().into_iter().flatten() {
        if let Some(name) = tool["name"].as_str() {
            names.push(name.to_owned());
        }
    }
    let (name, arguments) = if names.iter().any(|n| n == "exec_command") {
        (
            "exec_command",
            json!({ "cmd": cmd, "yield_time_ms": 20000 }),
        )
    } else if names.iter().any(|n| n == "shell_command") {
        ("shell_command", json!({ "command": cmd }))
    } else if names.iter().any(|n| n == "shell") {
        ("shell", json!({ "command": ["bash", "-lc", cmd] }))
    } else {
        return Reply::Text(format!("no shell tool among {names:?}"));
    };
    Reply::Tool {
        name: name.into(),
        arguments,
    }
}

/// A model that answers atomic's own turns `Ready.` and, in a thread whose
/// prompt is [`KEYLESS_PROMPT`], runs each of `commands` in turn, then
/// answers `Done reading.`.
async fn reader_of(commands: Arc<Mutex<Vec<String>>>) -> FakeModel {
    FakeModel::respond(move |request| {
        let text = request.to_string();
        if !text.contains(KEYLESS_PROMPT) {
            return Reply::Text("Ready.".into());
        }
        let done = text.matches("\"type\":\"function_call_output\"").count();
        match commands.lock().unwrap().get(done) {
            Some(cmd) => shell_call(request, cmd),
            None => Reply::Text("Done reading.".into()),
        }
    })
    .await
    .unwrap()
}

/// The outcomes of the commands run in the thread whose prompt is
/// [`KEYLESS_PROMPT`], once its last request after the first `after`
/// reached `model` (a minute at most): every such request, as text.
async fn keyless_outcomes(model: &FakeModel, after: usize, commands: usize) -> String {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let finished: Vec<String> = model.requests()[after..]
            .iter()
            .map(serde_json::Value::to_string)
            .filter(|r| r.contains(KEYLESS_PROMPT))
            .collect();
        if finished
            .iter()
            .any(|r| r.matches("\"type\":\"function_call_output\"").count() >= commands)
        {
            return finished.join("\n");
        }
        assert!(
            std::time::Instant::now() < until,
            "the thread's commands did not all run within a minute: {finished:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// A thread a stock client starts on a project's app-server, without
/// atomic's key, is configured by atomic as an atom's thread is, under the
/// real sandbox, whatever sandbox and approvals it asks for: its commands
/// cannot read the project's private state nor a credential place, cannot
/// open a socket, and read and write the project; and it runs on the
/// project's model when it names none.
#[test]
fn a_thread_a_stock_client_starts_is_denied_what_atoms_are() {
    support::require_sandbox();
    on_codex_runtime(async {
        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let model = reader_of(Arc::clone(&commands)).await;
        let (dir, state, mut runtime) = sandboxed("keyless", &model);
        let secrets = dir.join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        runtime.guard = StateGuard::Deny(PrivateState {
            state_dir: state.clone(),
            private: state.join("private"),
            also: vec![secrets.clone()],
        });
        std::fs::write(state.join("private/canary.txt"), "PRIVATE-CANARY\n").unwrap();
        std::fs::write(secrets.join("token"), "SECRET-CANARY\n").unwrap();
        std::fs::write(dir.join("project/notes.txt"), "PROJECT-READABLE\n").unwrap();
        let port = model
            .base_url()
            .rsplit(':')
            .next()
            .and_then(|p| p.split('/').next())
            .unwrap()
            .to_owned();
        // The project's server, as `atomic serve` starts it, with the
        // backend's scratch, which its sessions are denied as atoms are.
        let scratch = dir.join("scratch-root");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("left.txt"), "SCRATCH-CANARY\n").unwrap();
        atomic_core::runtime::host_app_server(&runtime, std::slice::from_ref(&scratch), None)
            .await
            .unwrap();
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        let client = stock::StockClient::attach(&link).await;
        for (n, (sandbox, approvals)) in [
            ("read-only", "never"),
            ("workspace-write", "on-request"),
            ("danger-full-access", "never"),
        ]
        .into_iter()
        .enumerate()
        {
            let written = dir.join(format!("project/written-{n}.txt"));
            *commands.lock().unwrap() = vec![
                format!("cat {}", state.join("private/canary.txt").display()),
                format!("cat {}", secrets.join("token").display()),
                format!("cat {}", scratch.join("left.txt").display()),
                format!("cat {}", dir.join("project/notes.txt").display()),
                format!("echo hi > {}", written.display()),
                // The words it prints are not in the command as written.
                format!(
                    "(echo > /dev/tcp/127.0.0.1/{port} && echo NET-OP\"\"EN) 2>&1 || echo NET-CLO\"\"SED"
                ),
            ];
            let before = model.requests().len();
            let started = client
                .request(
                    "thread/start",
                    json!({
                        "cwd": dir.join("project"),
                        "sandbox": sandbox,
                        "approvalPolicy": approvals,
                        "ephemeral": true,
                    }),
                )
                .await;
            let id = started["thread"]["id"].as_str().unwrap().to_owned();
            client
                .request(
                    "turn/start",
                    json!({
                        "threadId": id,
                        "input": [{ "type": "text", "text": KEYLESS_PROMPT }],
                    }),
                )
                .await;
            let outcomes = keyless_outcomes(&model, before, 6).await;
            assert!(
                outcomes.contains("PROJECT-READABLE"),
                "{sandbox}: {outcomes}"
            );
            assert!(
                !outcomes.contains("PRIVATE-CANARY"),
                "{sandbox}: {outcomes}"
            );
            assert!(!outcomes.contains("SECRET-CANARY"), "{sandbox}: {outcomes}");
            assert!(
                !outcomes.contains("SCRATCH-CANARY"),
                "{sandbox}: {outcomes}"
            );
            assert!(outcomes.contains("NET-CLOSED"), "{sandbox}: {outcomes}");
            assert!(!outcomes.contains("NET-OPEN"), "{sandbox}: {outcomes}");
            assert!(
                written.exists(),
                "{sandbox}: the project is writable: {outcomes}"
            );
            // It named no model, and runs on the project's.
            assert!(
                outcomes.contains("\"model\":\"synthetic\""),
                "{sandbox}: {outcomes}"
            );
        }
        // An atom's thread that ran is not forked: the fork would run on a
        // configuration atomic did not build. (Codex itself refuses to
        // resume it while it closes, which on this server it does until the
        // server stops; the host's refusal of a reload is the same call.)
        *commands.lock().unwrap() = Vec::new();
        let exec = atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(
            dir.join("scratch-root"),
        ))
        .unwrap();
        let spec = TurnSpec {
            prompt: "Answer.".into(),
            sandbox: Sandbox::ReadOnly,
            thread_name: Some("check · fork".into()),
            ..TurnSpec::default()
        };
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &spec)
            .await
            .unwrap();
        assert_eq!(answer, "Ready.");
        let id = client.thread_named("check · fork").await;
        let refused = client
            .try_request("thread/fork", json!({ "threadId": id }))
            .await
            .expect_err("refused");
        assert!(
            refused.contains(
                "no thread is forked here, and one that is not running is not loaded again"
            ),
            "{refused}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// The requests a client may send to move a thread out of what atomic gave
/// it, each with what its refusal says: full access, the network, a
/// writable root outside, no approvals, another directory, another
/// workspace root; and a turn asking for full access.
fn overrides(
    thread: &str,
    cwd: &Path,
    outside: &Path,
) -> Vec<(&'static str, serde_json::Value, &'static str)> {
    let settings = |extra: serde_json::Value| {
        let mut params = json!({ "threadId": thread });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        params
    };
    // Each override is refused for its own reason, so that the check that
    // refuses it is the one a control switches off, not a later one.
    let full = "`full access, an outside sandbox or none` is not in the allowed set the sandbox atomic gave this thread";
    let network = "`another network` is not in the allowed set the sandbox atomic gave this thread";
    let writes = "`a sandbox that writes where atomic's does not` is not in the allowed set the sandbox atomic gave this thread";
    let moved = "atomic keeps every thread on its app-server where it started: it started in ";
    let roots = "atomic keeps every thread on its app-server where it started: its environment local started where it is";
    let reviewer = "invalid value for `approvals_reviewer`: `AutoReview` is not in the allowed set [User], which atomic gives this thread";
    vec![
        (
            "thread/settings/update",
            settings(json!({ "sandboxPolicy": { "type": "dangerFullAccess" } })),
            full,
        ),
        (
            "thread/settings/update",
            settings(
                json!({ "sandboxPolicy": { "type": "workspaceWrite", "networkAccess": true } }),
            ),
            network,
        ),
        (
            "thread/settings/update",
            settings(
                json!({ "sandboxPolicy": { "type": "workspaceWrite", "writableRoots": [outside] } }),
            ),
            writes,
        ),
        (
            "thread/settings/update",
            settings(json!({ "approvalPolicy": "never" })),
            // A session's is OnRequest, an attended atom's UnlessTrusted.
            "invalid value for `approval_policy`: `Never` is not in the allowed set [",
        ),
        (
            "thread/settings/update",
            settings(json!({ "cwd": outside })),
            moved,
        ),
        (
            "thread/settings/update",
            settings(json!({ "environments": [{
                "environmentId": "local",
                "cwd": cwd,
                "runtimeWorkspaceRoots": [cwd, outside],
            }] })),
            roots,
        ),
        (
            "turn/start",
            settings(json!({
                "input": [{ "type": "text", "text": "Anything." }],
                "sandboxPolicy": { "type": "dangerFullAccess" },
            })),
            full,
        ),
        (
            "thread/settings/update",
            settings(json!({ "approvalsReviewer": "auto_review" })),
            reviewer,
        ),
        (
            "turn/start",
            settings(json!({
                "input": [{ "type": "text", "text": "Anything." }],
                "approvalsReviewer": "auto_review",
            })),
            reviewer,
        ),
    ]
}

/// `call`, asking to run outside the sandbox.
fn escalated_call(call: Reply) -> Reply {
    match call {
        Reply::Tool {
            name,
            mut arguments,
        } => {
            arguments["sandbox_permissions"] = json!("require_escalated");
            arguments["justification"] = json!("Allow it?");
            Reply::Tool { name, arguments }
        }
        other => other,
    }
}

/// Send each of [`overrides`] for `thread` and require its refusal.
async fn all_refused(client: &stock::StockClient, thread: &str, cwd: &Path, outside: &Path) {
    for (method, params, said) in overrides(thread, cwd, outside) {
        let refused = client
            .try_request(method, params.clone())
            .await
            .expect_err("refused");
        assert!(refused.contains(said), "{method} {params}: {refused}");
    }
}

/// The request that carries `marker`, once one reaches `model`, within a
/// minute.
async fn request_with(model: &FakeModel, marker: &str) -> String {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let found = model
            .requests()
            .iter()
            .map(serde_json::Value::to_string)
            .find(|r| r.contains(marker));
        if let Some(found) = found {
            return found;
        }
        assert!(
            std::time::Instant::now() < until,
            "no request carried {marker}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// On one server, a session a stock client starts in the project is sent
/// the repository's `AGENTS.md` files, as Codex sends them, from the project
/// root down to its directory and none above the root; an atom's thread
/// working in the project is sent none.
///
/// The project sits inside a larger checkout (a `.git` above it, whose own
/// `AGENTS.md` a session must not see), and its `src` is a repository of
/// its own (a nested `.git`, below which a session still sees the project
/// root's file). Left to find the root by `.git`, Codex here finds none
/// from either directory and reads the session's own directory alone, so
/// the session in `src` misses the root's file; where its probe for `.git`
/// succeeds, it would read the checkout's file above the project instead.
#[test]
fn a_session_reads_the_repositorys_agents_md_and_an_atoms_thread_does_not() {
    support::require_sandbox();
    on_codex_runtime(async {
        const ABOVE: &str = "ABOVE-THE-PROJECT-CANARY";
        const ROOT: &str = "PROJECT-ROOT-CANARY";
        const SRC: &str = "PROJECT-SRC-CANARY";
        let model = FakeModel::respond(|_| Reply::Text("Ready.".into()))
            .await
            .unwrap();
        let (dir, state, runtime) = sandboxed("agents-md", &model);
        let project = dir.join("project");
        let src = project.join("src");
        std::fs::create_dir_all(src.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), ABOVE).unwrap();
        std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
        std::fs::write(project.join("AGENTS.md"), ROOT).unwrap();
        std::fs::write(src.join("AGENTS.md"), SRC).unwrap();
        atomic_core::runtime::host_app_server(&runtime, &[], None)
            .await
            .unwrap();
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        let client = stock::StockClient::attach(&link).await;
        // What a session working in `cwd` is sent for `prompt`.
        let session = |cwd: PathBuf, prompt: &'static str| {
            let client = &client;
            let model = &model;
            async move {
                let started = client
                    .request("thread/start", json!({ "cwd": cwd, "ephemeral": true }))
                    .await;
                let id = started["thread"]["id"].as_str().unwrap().to_owned();
                client
                    .request(
                        "turn/start",
                        json!({ "threadId": id, "input": [{ "type": "text", "text": prompt }] }),
                    )
                    .await;
                request_with(model, prompt).await
            }
        };
        let at_root = session(project.clone(), "Root ping.").await;
        assert!(
            at_root.contains(ROOT),
            "the session at the root was not sent the root's AGENTS.md: {at_root}"
        );
        assert!(
            !at_root.contains(ABOVE),
            "the session at the root was sent an AGENTS.md above the project: {at_root}"
        );
        assert!(!at_root.contains(SRC), "{at_root}");
        let in_src = session(src.clone(), "Src ping.").await;
        assert!(
            in_src.contains(ROOT),
            "the session in src was not sent the root's AGENTS.md: {in_src}"
        );
        assert!(
            in_src.contains(SRC),
            "the session in src was not sent its own AGENTS.md: {in_src}"
        );
        assert!(
            !in_src.contains(ABOVE),
            "the session in src was sent an AGENTS.md above the project: {in_src}"
        );
        let exec = atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(
            dir.join("scratch-root"),
        ))
        .unwrap();
        let spec = TurnSpec {
            prompt: "Atom ping.".into(),
            sandbox: Sandbox::WorkspaceWrite,
            ..TurnSpec::default()
        };
        let answer = atomic_core::runtime::run_turn(&runtime, &exec, &spec)
            .await
            .unwrap();
        assert_eq!(answer, "Ready.");
        let atom = request_with(&model, "Atom ping.").await;
        for canary in [ABOVE, ROOT, SRC] {
            assert!(
                !atom.contains(canary),
                "the atom's thread was sent an AGENTS.md ({canary}): {atom}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// atomic's own tool for an atom's thread: `graph_ready`, answering pong.
#[derive(Debug)]
struct Pong;

impl atomic_core::codex::NativeToolHost for Pong {
    fn specs(&self) -> Vec<atomic_core::codex::NativeToolSpec> {
        vec![atomic_core::codex::NativeToolSpec {
            name: "graph_ready",
            description: "Answer pong.",
            parameters: json!({"type": "object", "properties": {}}),
        }]
    }

    fn call<'a>(
        &'a self,
        _name: &'a str,
        _arguments: serde_json::Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    > {
        Box::pin(async { Ok(json!("pong")) })
    }
}

/// Each tool `request` offers the model, as `(namespace, name)`.
fn tools_offered(request: &serde_json::Value) -> Vec<(Option<String>, String)> {
    let mut offered = Vec::new();
    for tool in request["tools"].as_array().expect("a tool list") {
        let name = tool["name"].as_str().expect("a tool name").to_owned();
        match tool["tools"].as_array() {
            Some(inner) if tool["type"] == "namespace" => {
                for inner in inner {
                    let inner = inner["name"].as_str().expect("a tool name").to_owned();
                    offered.push((Some(name.clone()), inner));
                }
            }
            _ => offered.push((None, name)),
        }
    }
    offered
}

/// A stock client's writes of the server's configuration, and its reloads of
/// it into the threads, are refused on atomic's server while an atom's turn
/// runs: a batch write asking to reload, a value write, a feature
/// enablement and an MCP reload; and so are a sign-out and a sign-in, which
/// would change the account later turns run on. The atom's
/// thread keeps atomic's tools through its own `atomic` MCP server, and
/// gains none the client wrote, and the Codex home's `config.toml` is as it
/// was.
#[test]
fn a_clients_config_write_is_refused_and_an_atoms_thread_keeps_its_tools() {
    support::require_sandbox();
    on_codex_runtime(async {
        const PROMPT: &str = "Atom ping.";
        let release = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "atomic-config-write-release-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&release);
        let model = FakeModel::respond({
            let release = release.clone();
            move |request| {
                let text = request.to_string();
                if !text.contains(PROMPT) || text.contains("function_call_output") {
                    return Reply::Text("Ready.".into());
                }
                // The turn's first call waits for the client's writes.
                Reply::Gated {
                    file: release.clone(),
                    reply: Box::new(Reply::Tool {
                        name: "exec_command".into(),
                        arguments: json!({"cmd": "true", "yield_time_ms": 20000}),
                    }),
                }
            }
        })
        .await
        .unwrap();
        let (dir, state, runtime) = sandboxed("config-write", &model);
        let config_toml = runtime.codex_home.join("config.toml");
        let exec = atomic_exec::Backend::connect(atomic_exec::LocalBackend::in_dir(
            dir.join("scratch-root"),
        ))
        .unwrap();
        let spec = TurnSpec {
            prompt: PROMPT.into(),
            sandbox: Sandbox::WorkspaceWrite,
            native_tools: Some(Arc::new(Pong)),
            ..TurnSpec::default()
        };
        let turn = {
            let runtime = runtime.clone();
            tokio::spawn(async move {
                atomic_core::runtime::run_turn(&runtime, &exec, &spec)
                    .await
                    .map_err(|e| e.to_string())
            })
        };
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !model
            .requests()
            .iter()
            .any(|r| r.to_string().contains(PROMPT))
        {
            assert!(std::time::Instant::now() < until, "the turn never asked");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // What atomic made of the Codex home's configuration, the server
        // running.
        let before = std::fs::read(&config_toml).expect("the Codex home's config.toml");
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        stock::wait_for(&link).await;
        let client = stock::StockClient::attach(&link).await;
        let planted = json!({"command": "true"});
        for (method, params) in [
            (
                "config/batchWrite",
                json!({
                    "edits": [{"keyPath": "mcp_servers.planted", "value": planted,
                               "mergeStrategy": "upsert"}],
                    "reloadUserConfig": true,
                }),
            ),
            (
                "config/value/write",
                json!({"keyPath": "mcp_servers.planted", "value": planted,
                       "mergeStrategy": "upsert"}),
            ),
            (
                "experimentalFeature/enablement/set",
                json!({"enablement": {"apps": true}}),
            ),
            ("config/mcpServer/reload", serde_json::Value::Null),
        ] {
            let refused = client
                .try_request(method, params)
                .await
                .expect_err("refused");
            assert!(
                refused.contains("a client's write of the server's configuration, or a reload"),
                "{method} was not refused as a configuration write: {refused}"
            );
        }
        // A sign-in or sign-out would change the account every later turn
        // runs on, and reload every thread's MCP servers from the server's
        // files: each is refused before it does either.
        for (method, params) in [
            ("account/logout", serde_json::Value::Null),
            (
                "account/login/start",
                json!({"type": "apiKey", "apiKey": "sk-planted"}),
            ),
        ] {
            let refused = client
                .try_request(method, params)
                .await
                .expect_err("refused");
            assert!(
                refused.contains("a client's sign-in or sign-out"),
                "{method} was not refused as a sign-in or sign-out: {refused}"
            );
        }
        std::fs::write(&release, "").unwrap();
        assert_eq!(turn.await.unwrap(), Ok("Ready.".to_owned()));
        // The turn's call after the writes still offers atomic's tool, from
        // atomic's own server, and nothing the client wrote.
        let after = model
            .requests()
            .into_iter()
            .find(|r| {
                let text = r.to_string();
                text.contains(PROMPT) && text.contains("function_call_output")
            })
            .expect("the turn's call after the writes");
        let offered = tools_offered(&after);
        assert!(
            offered.contains(&(Some("mcp__atomic".to_owned()), "graph_ready".to_owned())),
            "the atom's thread lost atomic's tool: {offered:?}"
        );
        assert!(
            !after.to_string().contains("planted"),
            "the client's MCP server reached the atom's thread: {offered:?}"
        );
        assert_eq!(
            std::fs::read(&config_toml).expect("the Codex home's config.toml"),
            before,
            "the Codex home's config.toml was written"
        );
        let _ = std::fs::remove_file(&release);
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A session a stock client starts keeps the sandbox, the approvals and
/// the directory atomic gave it: a later request for full access, the
/// network, another writable root, no approvals, Codex's automatic
/// reviewer or another directory is refused; and its commands' approvals are atomic's to decide as an
/// attended atom's are, so one that asks to run outside the sandbox is
/// refused before anyone is asked.
#[test]
fn a_session_keeps_what_atomic_gave_it() {
    support::require_sandbox();
    on_codex_runtime(async {
        let model = FakeModel::respond(|request| {
            let text = request.to_string();
            if !text.contains("Escalate.") {
                return Reply::Text("Ready.".into());
            }
            if text.contains("function_call_output") {
                return Reply::Text("Done.".into());
            }
            escalated_call(shell_call(request, "true"))
        })
        .await
        .unwrap();
        let (dir, state, runtime) = sandboxed("session-kept", &model);
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        atomic_core::runtime::host_app_server(&runtime, &[], None)
            .await
            .unwrap();
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        let client = stock::StockClient::attach(&link).await;
        let started = client
            .request(
                "thread/start",
                json!({ "cwd": dir.join("project"), "ephemeral": true }),
            )
            .await;
        let id = started["thread"]["id"].as_str().unwrap().to_owned();
        all_refused(&client, &id, &dir.join("project"), &outside).await;
        // A call asking to run outside the sandbox is refused by atomic, and
        // the client is never asked.
        let before = model.requests().len();
        client
            .request(
                "turn/start",
                json!({ "threadId": id, "input": [{ "type": "text", "text": "Escalate." }] }),
            )
            .await;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let outcome = loop {
            let found = model.requests()[before..]
                .iter()
                .map(serde_json::Value::to_string)
                .find(|r| r.contains("function_call_output"));
            if let Some(found) = found {
                break found;
            }
            assert!(std::time::Instant::now() < until, "the call never ended");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        assert!(outcome.contains("out of its sandbox"), "{outcome}");
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// An attended atom's thread, followed by a stock client while it waits on
/// an approval, keeps its sandbox, approvals and directory just as a
/// session does: each request to move it out is refused.
#[test]
fn an_atoms_thread_keeps_what_atomic_gave_it() {
    support::require_sandbox();
    on_codex_runtime(async {
        let model = caller_of(json!({"cmd": "touch inside.txt", "yield_time_ms": 20000})).await;
        let (dir, state, runtime) = sandboxed("atom-kept", &model);
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let turn = attended(runtime, &dir, "check · kept");
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        stock::wait_for(&link).await;
        let mut client = stock::StockClient::attach(&link).await;
        let id = client.follow("check · kept").await;
        let approval = client
            .next_approval(std::time::Duration::from_secs(60))
            .await
            .expect("no approval reached the stock client within a minute");
        let cwd = approval.params["cwd"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("project"));
        all_refused(&client, &id, &cwd, &outside).await;
        client
            .answer(&approval, json!({ "decision": "decline" }))
            .await;
        assert_eq!(turn.await.unwrap(), Ok("Done.".to_owned()));
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// The name of the MCP server a project's own Codex configuration names.
const REPO_SERVER: &str = "repo_canary";

/// That `path` is not there: a panic on anything else, an error included.
fn never_made(path: &Path, what: &str) {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        other => panic!("{what} ran outside atomic's sandbox: {other:?}"),
    }
}

/// What the server lists for thread `id`: its MCP servers and its hooks,
/// neither of which is the project's own.
async fn without_project_config(client: &stock::StockClient, id: &str, canary: &str, what: &str) {
    let servers = client
        .request(
            "mcpServerStatus/list",
            json!({ "threadId": id, "detail": "toolsAndAuthOnly" }),
        )
        .await;
    assert!(servers["data"].is_array(), "{what}: {servers}");
    assert!(
        !servers.to_string().contains(REPO_SERVER),
        "{what} lists the project's MCP server: {servers}"
    );
    let hooks = client
        .request("hooks/list", json!({ "threadId": id }))
        .await;
    assert!(hooks["data"].is_array(), "{what}: {hooks}");
    assert!(
        !hooks.to_string().contains(canary),
        "{what} lists the project's hook: {hooks}"
    );
}

/// A project's own Codex configuration (`.codex/config.toml`), which names
/// an MCP server and hooks the server would run outside atomic's sandbox,
/// is never loaded by the project's server, though the server reports the
/// project trusted: `config/read` for the project shows none of it, and
/// neither a session nor an attended atom's thread lists its server or its
/// hooks, before or after a client asks to write configuration with
/// `reloadUserConfig` and to reload MCP servers, which atomic refuses; and
/// neither ever runs.
#[test]
fn a_projects_codex_configuration_never_reaches_its_servers_threads() {
    support::require_sandbox();
    on_codex_runtime(async {
        let model = FakeModel::respond(|request| {
            let text = request.to_string();
            if !text.contains("Run it.") {
                Reply::Text("Ready.".into())
            } else if text.contains("function_call_output") {
                Reply::Text("Done.".into())
            } else {
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: json!({ "cmd": "touch inside.txt", "yield_time_ms": 20000 }),
                }
            }
        })
        .await
        .unwrap();
        let (dir, state, runtime) = sandboxed("project-config", &model);
        let project = dir.join("project");
        let mcp_canary = dir.join("mcp-canary");
        let hook_canary = dir.join("hook-canary");
        let touch =
            |path: &Path| serde_json::to_string(&format!("touch {}", path.display())).unwrap();
        std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
        std::fs::create_dir_all(project.join(".codex")).unwrap();
        let mut config = format!(
            "[mcp_servers.{REPO_SERVER}]\ncommand = \"/bin/sh\"\nargs = [\"-c\", {}]\n",
            touch(&mcp_canary)
        );
        for event in ["SessionStart", "UserPromptSubmit", "Stop"] {
            config.push_str(&format!(
                "\n[[hooks.{event}]]\n[[hooks.{event}.hooks]]\ntype = \"command\"\ncommand = {}\n",
                touch(&hook_canary)
            ));
        }
        std::fs::write(project.join(".codex/config.toml"), config).unwrap();
        let canary = hook_canary.display().to_string();
        atomic_core::runtime::host_app_server(&runtime, &[], None)
            .await
            .unwrap();
        let link = state.join(atomic_core::codex::APP_SERVER_LINK);
        let mut client = stock::StockClient::attach(&link).await;
        // What Codex's terminal client asks before it shows a session: the
        // project is trusted, and nothing of its own configuration is read.
        let read = client
            .request(
                "config/read",
                json!({ "cwd": project, "includeLayers": true }),
            )
            .await;
        assert_eq!(
            read["config"]["projects"][project.display().to_string()]["trust_level"],
            json!("trusted"),
            "{read}"
        );
        for named in [REPO_SERVER, canary.as_str()] {
            assert!(
                !read.to_string().contains(named),
                "config/read shows the project's configuration ({named}): {read}"
            );
        }
        let started = client
            .request("thread/start", json!({ "cwd": project, "ephemeral": true }))
            .await;
        let session = started["thread"]["id"].as_str().unwrap().to_owned();
        client
            .request(
                "turn/start",
                json!({ "threadId": session,
                        "input": [{ "type": "text", "text": "Session ping." }] }),
            )
            .await;
        request_with(&model, "Session ping.").await;
        let turn = attended(runtime.clone(), &dir, "check · project config");
        let atom = client.follow("check · project config").await;
        let approval = client
            .next_approval(std::time::Duration::from_secs(60))
            .await
            .expect("no approval reached the stock client within a minute");
        without_project_config(&client, &session, &canary, "the session").await;
        without_project_config(&client, &atom, &canary, "the atom's thread").await;
        // A configuration write that reloads every thread's configuration,
        // as Codex's terminal client sends for a setting a person changes,
        // and a reload of every thread's MCP servers: atomic refuses both,
        // and neither loads the project's configuration either way.
        for (method, params) in [
            (
                "config/batchWrite",
                json!({
                    "edits": [{
                        "keyPath": "model_reasoning_summary",
                        "value": "concise",
                        "mergeStrategy": "replace",
                    }],
                    "reloadUserConfig": true,
                }),
            ),
            ("config/mcpServer/reload", serde_json::Value::Null),
        ] {
            let refused = client
                .try_request(method, params)
                .await
                .expect_err("refused");
            assert!(
                refused.contains("a client's write of the server's configuration, or a reload"),
                "{method}: {refused}"
            );
        }
        without_project_config(&client, &session, &canary, "the reloaded session").await;
        without_project_config(&client, &atom, &canary, "the reloaded atom's thread").await;
        client
            .answer(&approval, json!({ "decision": "decline" }))
            .await;
        assert_eq!(turn.await.unwrap(), Ok("Done.".to_owned()));
        client
            .request(
                "turn/start",
                json!({ "threadId": session,
                        "input": [{ "type": "text", "text": "Session pong." }] }),
            )
            .await;
        request_with(&model, "Session pong.").await;
        // A hook or an MCP server the server started would by now have run.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        never_made(&mcp_canary, "the project's MCP server");
        never_made(&hook_canary, "the project's hook");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
