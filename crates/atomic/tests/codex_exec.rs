// SPDX-License-Identifier: Apache-2.0

//! `atomic exec`: Codex's non-interactive mode, linked unforked into atomic,
//! run through atomic's own entry point against the scripted fake model on
//! loopback, under session permissions.
//!
//! No provider and no network: the model is atomic's configured endpoint,
//! the fake model, and every proxy variable points at a closed port on
//! loopback, so anything the session tries to fetch from anywhere but
//! loopback fails. Each test runs in a scratch directory of its own with
//! its own home directory and atomic home.
//!
//! The tests whose sessions start need bubblewrap and unprivileged user
//! namespaces (Codex reads the checkout's instructions through its sandbox
//! once anything is denied), so they run with the `sandbox-tests` feature (and
//! `ATOMIC_DEV_SANDBOX=on` in the development container); with the feature
//! on, a sandbox that cannot start fails them.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

#[cfg(feature = "sandbox-tests")]
mod support;

use atomic_core::testing::FakeModel;
#[cfg(feature = "sandbox-tests")]
use atomic_core::testing::Reply;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

#[cfg(feature = "sandbox-tests")]
const ANSWER: &str = "Hello from the scripted fake model.";

/// How long one `atomic exec` may take before the test kills it.
const RUN_LIMIT: Duration = Duration::from_secs(180);

/// A fresh scratch directory under Cargo's target tmp: `work`, a git
/// repository of its own where the session runs, and a home directory and
/// atomic home of the test's own.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("codex-exec")
            .join(name);
        if dir.exists() {
            // A run that stopped part way may have left a closed directory.
            let _ = std::fs::set_permissions(
                dir.join("closed"),
                std::fs::Permissions::from_mode(0o700),
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
        for sub in ["work", "home/.config"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.join("work"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(git.success());
        Self { dir }
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// The atomic binary in `work`, with nothing of the person's: its own
    /// `HOME` and atomic home, no `CODEX_HOME`, atomic's endpoint at
    /// `model_url`, and every proxy at a closed port on loopback, for all
    /// but loopback.
    fn atomic(&self, model_url: &str, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_atomic"));
        c.args(args)
            .current_dir(self.work())
            .env("HOME", self.home())
            .env("XDG_DATA_HOME", self.dir.join("atomic-home"))
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
            .env("ATOMIC_MODEL_BASE_URL", model_url)
            .env("ATOMIC_MODEL", "synthetic")
            .env("RUST_LOG", "error")
            .stdin(Stdio::null());
        for name in [
            "CODEX_HOME",
            "CODEX_SQLITE_HOME",
            "CODEX_EXEC_SERVER_URL",
            "OPENAI_API_KEY",
            "ATOMIC_HOME",
            "ATOMIC_DATABASE_URL",
            "ATOMIC_EXECUTOR_ID",
            "ATOMIC_MODEL_API_KEY_ENV",
        ] {
            c.env_remove(name);
        }
        for proxy in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            c.env(proxy, "http://127.0.0.1:9");
        }
        c.env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost");
        c
    }

    /// Run `command` to its end, or kill it after [`RUN_LIMIT`].
    fn run(&self, mut command: Command) -> Output {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let child = command.spawn().unwrap();
        let id = child.id();
        let (done, waited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(child.wait_with_output());
        });
        match waited.recv_timeout(RUN_LIMIT) {
            Ok(out) => out.unwrap(),
            Err(_) => {
                // The child leads its own group, so the group's id is its pid.
                if let Ok(group) = libc::pid_t::try_from(id) {
                    // SAFETY: killpg only sends a signal.
                    #[allow(unsafe_code)]
                    unsafe {
                        libc::killpg(group, libc::SIGKILL);
                    }
                }
                panic!("atomic exec ran past {RUN_LIMIT:?}");
            }
        }
    }

    /// The project's state directory, as atomic names it here.
    fn state_dir(&self) -> PathBuf {
        let out = self.run(self.atomic("http://127.0.0.1:9/v1", &["debug", "state-dir"]));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Every file below `dir`, recursively.
#[cfg(feature = "sandbox-tests")]
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(d) = stack.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("read {}: {e}", d.display()),
        };
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                found.push(entry.path());
            }
        }
    }
    found
}

/// `atomic exec PROMPT` runs one turn on atomic's endpoint and exits 0,
/// with the model's answer on stdout. Nothing of the session is saved in
/// the Codex home, and what Codex records goes in the project's private
/// records.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_answers_on_atomics_endpoint_and_exits_zero() {
    support::require_sandbox();
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let s = Scratch::new("answers");
    // Named before the session, not after: a later atomic command moves the
    // databases it finds in the Codex home into the private records.
    let codex_home = s.state_dir().join("codex");
    let out = s.run(s.atomic(&model.base_url(), &["exec", "Say hello."]));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains(ANSWER), "the answer is on stdout: {stdout}");
    // The turn's request carries the prompt, to atomic's endpoint and model.
    let requests = model.requests();
    let turn: Vec<_> = requests
        .iter()
        .filter(|r| r["input"].to_string().contains("Say hello."))
        .collect();
    assert!(
        !turn.is_empty(),
        "the prompt reached atomic's endpoint: {requests:?}"
    );
    assert!(
        turn.iter().all(|r| r["model"] == "synthetic"),
        "on atomic's model: {:?}",
        requests.iter().map(|r| &r["model"]).collect::<Vec<_>>()
    );
    // atomic makes the terminal client's prompt history, empty, before any
    // thread: nothing is in it.
    let saved: Vec<_> = files(&codex_home)
        .into_iter()
        .filter(|p| {
            let named = p.strip_prefix(&codex_home).unwrap();
            let kept = named.starts_with("sessions")
                || named.starts_with("archived_sessions")
                || named.ends_with("history.jsonl");
            kept && std::fs::metadata(p).map_or(true, |m| m.len() > 0)
        })
        .collect();
    assert_eq!(saved, Vec::<PathBuf>::new(), "no transcript is saved");
    assert!(
        !files(&codex_home)
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "sqlite")),
        "no database in the Codex home"
    );
    let records = codex_home
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .unwrap()
        .join("private")
        .join(codex_home.parent().and_then(Path::file_name).unwrap())
        .join("codex");
    assert!(
        records.join("state_5.sqlite").is_file(),
        "Codex's state database is in the private records: {:?}",
        files(&records)
    );
}

/// With `--json` right after `exec`, Codex prints its own event stream:
/// atomic's global `--json` does not take it.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_json_prints_codexs_event_stream() {
    support::require_sandbox();
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let s = Scratch::new("json");
    let out = s.run(s.atomic(&model.base_url(), &["exec", "--json", "Say hello."]));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{l:?} is not JSON: {e}")))
        .collect();
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"thread.started"), "{kinds:?}");
    assert_eq!(kinds.last(), Some(&"turn.completed"), "{kinds:?}");
    assert!(kinds.contains(&"turn.started"), "{kinds:?}");
    assert!(
        events.iter().any(|e| e["type"] == "item.completed"
            && e["item"]["type"] == "agent_message"
            && e["item"]["text"] == ANSWER),
        "the answer is an item of the stream: {stdout}"
    );
}

/// A flag or setting that would weaken session permissions is refused,
/// with what and why, before anything reaches the model.
#[test]
fn exec_refuses_flags_and_settings_that_weaken_session_permissions() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("refused");
    for (args, said) in [
        (
            &["exec", "--dangerously-bypass-approvals-and-sandbox", "p"][..],
            "atomic exec: --dangerously-bypass-approvals-and-sandbox (--yolo) is refused: it runs \
             commands with no sandbox",
        ),
        (
            &["exec", "--sandbox", "danger-full-access", "p"][..],
            "atomic exec: --sandbox danger-full-access is refused: it runs commands with no sandbox",
        ),
        (
            &["exec", "--approve-for-me", "p"][..],
            "atomic exec: --approve-for-me is refused: a model reviewer could approve a command \
             outside the sandbox",
        ),
        (
            &["exec", "-c", "sandbox_mode=\"danger-full-access\"", "p"][..],
            "atomic exec: -c sandbox_mode is refused: atomic exec takes only model, \
             model_reasoning_effort, model_reasoning_summary, model_verbosity, \
             hide_agent_reasoning, show_raw_agent_reasoning with -c",
        ),
        (
            &["exec", "-c", "approval_policy=\"on-request\"", "p"][..],
            "atomic exec: -c approval_policy is refused: atomic exec takes only model, \
             model_reasoning_effort, model_reasoning_summary, model_verbosity, \
             hide_agent_reasoning, show_raw_agent_reasoning with -c",
        ),
    ] {
        let out = s.run(s.atomic(&model.base_url(), args));
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(stderr.lines().any(|l| l == said), "{args:?}: {stderr}");
    }
    // atomic's own flags before exec would be read as atomic's.
    let out = s.run(s.atomic(&model.base_url(), &["--json", "exec", "p"]));
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("\"kind\":\"exec.after_flags\""),
        "refused as misplaced: {stdout}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A setting in the Codex home's own configuration that widens the session
/// profile atomic names is refused before the session starts: the
/// configuration Codex resolves from every layer is checked.
#[test]
fn exec_refuses_a_configuration_that_widens_its_permissions() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("widened");
    let codex_home = s.state_dir().join("codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    std::fs::write(
        codex_home.join("config.toml"),
        "[permissions.atomic-session.filesystem]\n\"/\" = \"write\"\n",
    )
    .unwrap();
    let out = s.run(s.atomic(&model.base_url(), &["exec", "p"]));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "error: Codex's configuration would give the session filesystem access other than \
             atomic's session permissions"
        ),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A working directory atomic cannot read the metadata of, here because its
/// parent is closed to its owner, refuses the session: its denials are
/// worked out for that directory.
#[test]
fn exec_refuses_a_working_directory_it_cannot_read() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("closed-cwd");
    let closed = s.dir.join("closed");
    std::fs::create_dir_all(closed.join("inner")).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let inner = closed.join("inner");
    let out = s.run(s.atomic(
        &model.base_url(),
        &["exec", "-C", inner.to_str().unwrap(), "p"],
    ));
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: read the working directory {}: Permission denied (os error 13)",
            inner.display()
        )),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// Set in a child's environment: a JSON object with what the child runs.
const CHILD: &str = "ATOMIC_TEST_CODEX_EXEC_CHILD";
/// What a child prints when the session refused to start, before the error.
const REFUSED: &str = "codex_exec refused: ";

/// What [`codex_exec_child`] runs.
#[derive(serde::Serialize, serde::Deserialize)]
struct Child {
    /// The Codex home `dispatch` points `CODEX_HOME` at.
    dispatch_home: PathBuf,
    /// The session's `codex_home`.
    codex_home: PathBuf,
    records: PathBuf,
    /// The project's state directory, whose denials the session has;
    /// `None` for none.
    state_dir: Option<PathBuf>,
    /// The directory whose state the session has.
    root: PathBuf,
    args: Vec<String>,
}

/// The session's process: run only when a test starts this binary again
/// with [`CHILD`] set, entering through `atomic_core::codex::dispatch` as
/// the atomic binary does, with an `Exec` the binary never builds. It exits
/// with the session's exit code, or 3 when it refused to start.
#[test]
#[ignore = "the session's process, started by the tests below"]
fn codex_exec_child() {
    let child: Child = serde_json::from_str(&std::env::var(CHILD).unwrap()).unwrap();
    let dispatch_home = child.dispatch_home.clone();
    let result = atomic_core::codex::dispatch(&dispatch_home, move |paths| async move {
        let exec = atomic_core::codex_client::Exec {
            args: child.args.into_iter().map(Into::into).collect(),
            codex_home: child.codex_home,
            records: child.records,
            endpoint: atomic_core::codex::ModelEndpoint {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            },
            guard: match child.state_dir {
                Some(dir) => atomic_core::codex::StateGuard::deny_state_dir(dir).unwrap(),
                None => atomic_core::codex::StateGuard::NoProjectState,
            },
            denied: Vec::new(),
            root: child.root,
        };
        let code = match exec.run(&paths).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{REFUSED}{e:#}");
                3
            }
        };
        std::process::exit(code);
    });
    panic!("dispatch returned: {result:?}");
}

impl Scratch {
    /// This test binary as `child`'s process, in `work`.
    fn child(&self, child: &Child) -> Output {
        let mut c = self.atomic("http://127.0.0.1:9/v1", &[]);
        c.args([
            "--ignored",
            "--exact",
            "codex_exec_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, serde_json::to_string(child).unwrap());
        // Not atomic: this test binary.
        let mut run = Command::new(std::env::current_exe().unwrap());
        run.args(c.get_args())
            .current_dir(self.work())
            .stdin(Stdio::null());
        for (k, v) in c.get_envs() {
            match v {
                Some(v) => run.env(k, v),
                None => run.env_remove(k),
            };
        }
        self.run(run)
    }
}

/// The error a refused child printed, from its standard error.
fn refusal(out: &Output) -> String {
    let stderr = text(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(3),
        "the session was refused: {stderr}"
    );
    stderr
        .lines()
        .find_map(|l| l.strip_prefix(REFUSED))
        .unwrap_or_else(|| panic!("no refusal in: {stderr}"))
        .to_owned()
}

/// A process whose `CODEX_HOME` is not the session's Codex home is refused
/// before the session starts: it would read another home's configuration
/// and sign-in.
#[test]
fn exec_refuses_another_codex_home() {
    let s = Scratch::new("other-home");
    let (ours, other) = (s.dir.join("codex"), s.dir.join("person-codex"));
    let out = s.child(&Child {
        dispatch_home: ours.clone(),
        codex_home: other.clone(),
        records: s.dir.join("private/codex"),
        state_dir: Some(s.dir.join("state")),
        root: s.work(),
        args: vec!["p".into()],
    });
    assert_eq!(
        refusal(&out),
        format!(
            "CODEX_HOME is {}, not atomic's Codex home {}: Codex's non-interactive mode would \
             read another Codex home's configuration and sign-in",
            ours.display(),
            other.display()
        )
    );
}

/// A session given no project state to deny its commands is refused.
#[test]
fn exec_refuses_a_session_with_no_denials() {
    let s = Scratch::new("no-state");
    let home = s.dir.join("codex");
    let out = s.child(&Child {
        dispatch_home: home.clone(),
        codex_home: home,
        records: s.dir.join("private/codex"),
        state_dir: None,
        root: s.work(),
        args: vec!["p".into()],
    });
    assert_eq!(
        refusal(&out),
        "atomic exec needs a project's state to deny its commands, and was given none"
    );
}

/// A records directory that cannot be made, here because its parent is
/// closed to its owner, refuses the session before it starts.
#[test]
fn exec_refuses_records_it_cannot_make_private() {
    let s = Scratch::new("closed-records");
    let closed = s.dir.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let records = closed.join("codex");
    let home = s.dir.join("codex");
    let out = s.child(&Child {
        dispatch_home: home.clone(),
        codex_home: home,
        records: records.clone(),
        state_dir: Some(s.dir.join("state")),
        root: s.work(),
        args: vec!["p".into()],
    });
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = refusal(&out);
    assert!(
        err.starts_with(&format!("make {} private: ", records.display())),
        "{err}"
    );
    assert!(err.ends_with("(os error 13)"), "permission denied: {err}");
    assert!(!records.exists(), "the records directory was not made");
}

/// Codex told to run the session's commands on an exec-server elsewhere
/// is refused: atomic's sandbox helper would not hold their denials there.
#[test]
fn exec_refuses_commands_on_another_machine() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("remote");
    let mut command = s.atomic(&model.base_url(), &["exec", "p"]);
    command.env("CODEX_EXEC_SERVER_URL", "ws://127.0.0.1:9");
    let out = s.run(command);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "error: Codex would run the session's commands on another machine, which its Codex \
             home's environments.toml or CODEX_EXEC_SERVER_URL names, where atomic cannot hold \
             their denials"
        ),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A working directory outside the directory whose state atomic exec has
/// is refused: the session's records and denials would be another's.
#[test]
fn exec_refuses_a_working_directory_outside_its_state() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("outside-cwd");
    let outside = s.dir.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let out = s.run(s.atomic(
        &model.base_url(),
        &["exec", "-C", outside.to_str().unwrap(), "p"],
    ));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: the working directory {} is outside {}, whose state atomic exec was started \
             with: run atomic exec from inside it",
            outside.display(),
            s.work().display()
        )),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A Codex sign-in in the Codex home refuses the session: Codex would sign
/// in with it, and fetch what a workspace manages for it.
#[test]
fn exec_refuses_a_codex_sign_in_in_its_codex_home() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("codex-auth");
    let auth = s.state_dir().join("codex/auth.json");
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, "{}").unwrap();
    let out = s.run(s.atomic(&model.base_url(), &["exec", "p"]));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: {} holds a Codex sign-in, which atomic exec does not use: remove it",
            auth.display()
        )),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A `PATH` through which Codex, running git outside the sandbox, could run
/// a program a command made is refused: a relative entry, and one inside
/// the working directory.
#[test]
fn exec_refuses_a_path_a_command_could_plant_a_program_on() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("path");
    let system = std::env::var("PATH").unwrap();
    let inside = s.work().join("bin");
    // A directory that does not exist yet, under a link into the working
    // directory.
    let link = s.dir.join("link");
    std::os::unix::fs::symlink(s.work(), &link).unwrap();
    let linked = link.join("bin");
    for (path, said) in [
        (
            format!("bin:{system}"),
            "error: PATH holds \"bin\", which is not an absolute directory: Codex runs git from \
             it outside the sandbox, so a program a command made there would run unconfined"
                .to_owned(),
        ),
        (
            format!("{}:{system}", inside.display()),
            format!(
                "error: PATH holds {}, inside {}, the session's working or temporary directory: \
                 Codex runs git from PATH outside the sandbox, so a program put there would run \
                 unconfined",
                inside.display(),
                s.work().display()
            ),
        ),
        (
            format!("{}:{system}", linked.display()),
            format!(
                "error: PATH holds {}, inside {}, the session's working or temporary directory: \
                 Codex runs git from PATH outside the sandbox, so a program put there would run \
                 unconfined",
                linked.display(),
                s.work().display()
            ),
        ),
    ] {
        let mut command = s.atomic(&model.base_url(), &["exec", "p"]);
        command.env("PATH", &path);
        let out = s.run(command);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{path}: {stderr}");
        assert!(stderr.contains(&said), "{path}: {stderr}");
    }
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// An endpoint whose key is kept in a variable the session's commands are
/// given is refused: the key would reach them.
#[test]
fn exec_refuses_a_key_kept_in_a_variable_commands_get() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("key-variable");
    let mut command = s.atomic(&model.base_url(), &["exec", "p"]);
    command
        .env("ATOMIC_MODEL_API_KEY_ENV", "LC_TIME")
        .env("LC_TIME", "canary-key");
    let out = s.run(command);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "error: the endpoint's key is in LC_TIME, which every command's environment \
             carries: keep it in a variable of its own"
        ),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// A working directory that is a file refuses the session.
/// A directory that holds an atomic home not made yet, named through a
/// link, is refused before the atomic home is made.
#[test]
fn exec_refuses_a_directory_holding_an_atomic_home_through_a_link() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("linked-atomic-home");
    let real = s.dir.join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, s.dir.join("link")).unwrap();
    let mut command = s.atomic(&model.base_url(), &["exec", "Look around."]);
    command
        .env("ATOMIC_HOME", s.dir.join("link/atomic-home"))
        .current_dir(&real);
    let out = s.run(command);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let real = std::fs::canonicalize(&real).unwrap();
    let said = format!(
        "{} is too broad to work in: it holds {}, which a session there could write",
        real.display(),
        real.join("atomic-home").display()
    );
    assert!(stderr.contains(&said), "{said}: {stderr}");
    assert!(
        !real.join("atomic-home").exists(),
        "the atomic home was not made"
    );
}

/// `atomic exec` in a project that is in the atomic home, such as an atom's
/// worktree, is refused before it makes any state or calls the model.
#[test]
fn exec_refuses_a_project_in_the_atomic_home() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("in-atomic-home");
    let worktree = s.dir.join("atomic-home/atomic/projects/p/worktrees/a1");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join("atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
    let mut command = s.atomic(&model.base_url(), &["exec", "Look around."]);
    command.current_dir(&worktree);
    let out = s.run(command);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let home = std::fs::canonicalize(s.dir.join("atomic-home/atomic")).unwrap();
    let said = format!(
        "{} is too broad to work in: it is in the atomic home, {}, which holds atomic's own state",
        std::fs::canonicalize(&worktree).unwrap().display(),
        home.display()
    );
    assert!(stderr.contains(&said), "{said}: {stderr}");
    assert_eq!(model.calls(), 0, "nothing reached the model");
    let made: Vec<_> = std::fs::read_dir(home.join("projects"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(made, ["p"], "no state was made for it");
}

/// Outside a project, `atomic exec` refuses to work in a directory too
/// broad for a session, before it makes any state or calls the model: a
/// filesystem root, the home directory, a link to it, a directory in the
/// atomic home, and a credential place atomic denies.
#[test]
fn exec_refuses_a_directory_too_broad_to_work_in() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("too-broad");
    let home = s.home();
    let link = s.dir.join("home-link");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    let atomic_home = s.dir.join("atomic-home/atomic/projects");
    let ssh = home.join(".ssh");
    for dir in [&atomic_home, &ssh] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for (dir, why) in [
        (PathBuf::from("/"), "it is a filesystem root".to_owned()),
        (home.clone(), "it is your home directory".to_owned()),
        (link.clone(), "it is your home directory".to_owned()),
        (
            atomic_home.clone(),
            format!(
                "it is in the atomic home, {}, which holds atomic's own state",
                std::fs::canonicalize(s.dir.join("atomic-home/atomic"))
                    .unwrap()
                    .display()
            ),
        ),
        (
            ssh.clone(),
            format!(
                "it is in {}, which atomic denies every atom's commands",
                ssh.display()
            ),
        ),
        // The directory above the home and the atomic home.
        (
            s.dir.clone(),
            format!(
                "it holds {}, which a session there could write",
                std::fs::canonicalize(&home).unwrap().display()
            ),
        ),
    ] {
        let mut command = s.atomic(&model.base_url(), &["exec", "Look around."]);
        command.current_dir(&dir);
        let out = s.run(command);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{}: {stderr}", dir.display());
        // The working directory is the one the link leads to, as the
        // kernel resolves it.
        let said = format!(
            "{} is too broad to work in: {why}",
            std::fs::canonicalize(&dir).unwrap().display()
        );
        assert!(stderr.contains(&said), "{said}: {stderr}");
        assert!(stderr.contains("cd into a project directory"), "{stderr}");
    }
    assert_eq!(model.calls(), 0, "nothing reached the model");
    let made: Vec<_> = std::fs::read_dir(&atomic_home)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        made,
        Vec::<PathBuf>::new(),
        "no state was made for a refused directory"
    );
}

#[test]
fn exec_refuses_a_working_directory_that_is_a_file() {
    let rt = runtime();
    let model = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let s = Scratch::new("file-cwd");
    let file = s.work().join("note.txt");
    std::fs::write(&file, "a file\n").unwrap();
    let out = s.run(s.atomic(
        &model.base_url(),
        &["exec", "-C", file.to_str().unwrap(), "p"],
    ));
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "error: the working directory {} is not a directory",
            file.display()
        )),
        "{stderr}"
    );
    assert_eq!(model.calls(), 0, "nothing reached the model");
}

/// The command output the model was sent back, from its later requests.
#[cfg(feature = "sandbox-tests")]
fn tool_outputs(model: &FakeModel) -> String {
    model
        .requests()
        .iter()
        .flat_map(|r| r["input"].as_array().cloned().unwrap_or_default())
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| item["output"].to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A command the model runs edits a file in the working directory, and the
/// session exits 0 with the model's answer.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_edits_a_file_in_its_working_directory() {
    check_exec_edit(false);
}

// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_collects_the_edit_output_after_the_command_yields() {
    check_exec_edit(true);
}

#[cfg(feature = "sandbox-tests")]
fn check_exec_edit(wait_for_poll: bool) {
    support::require_sandbox();
    let s = Scratch::new(if wait_for_poll {
        "edits-after-poll"
    } else {
        "edits"
    });
    let release = s.work().join("continue-edit");
    let edit = "printf 'edited\\n' > note.txt && cat note.txt && echo wrote-it";
    // In the delayed case only the model's first poll lets the edit proceed.
    let command = if wait_for_poll {
        format!("while [ ! -f continue-edit ]; do sleep 0.1; done; {edit}")
    } else {
        edit.to_owned()
    };
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(move |request| {
            if request.to_string().contains("Generate a concise") {
                return Reply::Text("A title".into());
            }
            let output = request["input"].as_array().and_then(|items| {
                items.iter().rev().find(|item| item["type"] == "function_call_output")
            });
            if let Some(output) = output {
                let text = output["output"].as_str().expect("edit tool output");
                if let Some(id) = text.lines().find_map(|line| line.strip_prefix("Process running with session ID ")) {
                    if wait_for_poll {
                        std::fs::write(&release, "").expect("release fixture edit");
                    }
                    return Reply::Tool {
                        name: "write_stdin".into(),
                        arguments: serde_json::json!({"session_id": id.parse::<i32>().expect("edit session id"), "chars": "", "yield_time_ms": 1000}),
                    };
                }
                return Reply::Text(ANSWER.into());
            }
            Reply::Tool {
                name: "exec_command".into(),
                arguments: serde_json::json!({
                    "cmd": command,
                    "yield_time_ms": if wait_for_poll { 1 } else { 20000 }
                }),
            }
        }))
        .unwrap();
    let out = s.run(s.atomic(&model.base_url(), &["exec", "Write the note."]));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.contains(ANSWER), "{stdout}");
    assert_eq!(
        std::fs::read_to_string(s.work().join("note.txt")).unwrap(),
        "edited\n"
    );
    let outputs = tool_outputs(&model);
    assert!(outputs.contains("wrote-it"), "{outputs}");
    assert!(outputs.contains("Process exited with code 0"), "{outputs}");
    if wait_for_poll {
        assert!(
            outputs.contains("Process running with session ID "),
            "{outputs}"
        );
    }
}

/// The session's commands get Codex's core variables, the time zone and
/// locale, and the session's own temporary directory, and nothing
/// else of atomic's environment: not the variable that holds the endpoint's
/// key, whatever it is called, nor any other credential. They reach no
/// network, loopback included.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_commands_get_a_narrow_environment_and_no_network() {
    support::require_sandbox();
    let rt = runtime();
    let probe = rt.block_on(FakeModel::start(Vec::new())).unwrap();
    let port = probe
        .base_url()
        .rsplit(':')
        .next()
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let cmd = format!(
        "env; echo; python3 -c 'import socket; socket.create_connection((\"127.0.0.1\", {port}), 2)'; \
         echo net=$?; echo looked"
    );
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": cmd, "yield_time_ms": 20000}),
            },
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let s = Scratch::new("environment");
    let state = s.state_dir();
    let mut command = s.atomic(&model.base_url(), &["exec", "Look at the environment."]);
    for (name, value) in [
        // The endpoint's key, in a variable whose name no pattern withholds.
        ("ATOMIC_MODEL_API_KEY_ENV", "LC_LLM_CREDENTIAL"),
        ("LC_LLM_CREDENTIAL", "canary-endpoint-key"),
        ("FOO_TOKEN", "canary-token"),
        ("MYSQL_PWD", "canary-mysql"),
        // ssh forwards any LC_* a client sends.
        ("LC_DEPLOY_PASS", "canary-deploy"),
        ("REDIS_URL", "redis://user:canary-redis@db"),
        ("TZ", "UTC"),
        ("LANG", "C.UTF-8"),
        ("LC_TIME", "C"),
    ] {
        command.env(name, value);
    }
    let out = s.run(command);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let seen = tool_outputs(&model);
    assert!(seen.contains("looked"), "the command ran: {seen}");
    for canary in [
        "canary-endpoint-key",
        "canary-token",
        "canary-mysql",
        "canary-redis",
        "canary-deploy",
    ] {
        assert!(
            !seen.contains(canary),
            "{canary} reached the command: {seen}"
        );
    }
    for given in [
        "TZ=UTC",
        "LANG=C.UTF-8",
        "LC_TIME=C",
        &format!("HOME={}", s.home().display()),
        "PATH=",
    ] {
        assert!(seen.contains(given), "{given} was given: {seen}");
    }
    let tmp = format!("TMPDIR={}", state.join("tmp/turn-").display());
    assert!(seen.contains(&tmp), "the session's own TMPDIR: {seen}");
    assert!(seen.contains("net=1"), "no network: {seen}");
    assert_eq!(
        probe.calls(),
        0,
        "nothing reached loopback from the command"
    );
}

/// The atomic home's `scratch/`, not there when the session starts, is
/// denied all the same: the session makes it, so what an atom's workspace
/// puts there while the session runs is denied to its later commands.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_commands_cannot_read_scratch_made_during_the_session() {
    support::require_sandbox();
    let s = Scratch::new("scratch-later");
    let scratch = s.dir.join("atomic-home/atomic/scratch");
    let _ = std::fs::remove_dir_all(&scratch);
    let canary = scratch.join("x/run/a1/canary.txt");
    let read = format!("cat {}; echo scratch=$?; echo looked", canary.display());
    let planted = canary.clone();
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::respond(move |request| {
            let text = request.to_string();
            if text.contains("Generate a concise") {
                return Reply::Text("A title".into());
            }
            match text.matches("\"type\":\"function_call_output\"").count() {
                0 if text.contains("Look around.") => Reply::Tool {
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": "echo first", "yield_time_ms": 20000}),
                },
                // Between its commands, as an atom's workspace would.
                1 => {
                    std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
                    std::fs::write(&planted, "canary-scratch\n").unwrap();
                    Reply::Tool {
                        name: "exec_command".into(),
                        arguments: serde_json::json!({"cmd": read.clone(), "yield_time_ms": 20000}),
                    }
                }
                2 => Reply::Text(ANSWER.into()),
                _ => Reply::Text("A title".into()),
            }
        }))
        .unwrap();
    let out = s.run(s.atomic(&model.base_url(), &["exec", "Look around."]));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let seen = tool_outputs(&model);
    assert!(seen.contains("looked"), "the second command ran: {seen}");
    assert!(!seen.contains("canary-scratch"), "{seen}");
    assert!(seen.contains("scratch=1"), "{seen}");
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(&scratch).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700, "the session made the scratch home private");
}

/// The session's commands cannot read the atomic home's `scratch/`, where
/// every project's atoms keep their scratch homes and temporary
/// directories, whether the session runs in a project or in a directory
/// with no manifest.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_commands_cannot_read_other_projects_scratch() {
    support::require_sandbox();
    for (case, manifest) in [("no manifest", false), ("a project", true)] {
        let s = Scratch::new(if manifest {
            "scratch-project"
        } else {
            "scratch-bare"
        });
        if manifest {
            std::fs::write(s.work().join("atomic.yaml"), "atomic: 1\nname: notes\n").unwrap();
        }
        let canary = s
            .dir
            .join("atomic-home/atomic/scratch/other-project/a1/home/canary.txt");
        std::fs::create_dir_all(canary.parent().unwrap()).unwrap();
        std::fs::write(&canary, "canary-scratch\n").unwrap();
        let cmd = format!("cat {}; echo scratch=$?; echo looked", canary.display());
        let rt = runtime();
        let model = rt
            .block_on(FakeModel::start(vec![
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: serde_json::json!({"cmd": cmd, "yield_time_ms": 20000}),
                },
                Reply::Text(ANSWER.into()),
                Reply::Text("A title".into()),
            ]))
            .unwrap();
        let out = s.run(s.atomic(&model.base_url(), &["exec", "Look around."]));
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(
            out.status.code(),
            Some(0),
            "{case}: stdout: {stdout}\nstderr: {stderr}"
        );
        let seen = tool_outputs(&model);
        assert!(seen.contains("looked"), "{case}: the command ran: {seen}");
        assert!(!seen.contains("canary-scratch"), "{case}: {seen}");
        assert!(seen.contains("scratch=1"), "{case}: {seen}");
    }
}

/// The session's commands cannot read developer tools' credentials, git's
/// own configuration or the Kerberos credential cache KRB5CCNAME names.
/// git still runs: with the person's global configuration denied it carries
/// on without it, so neither its aliases nor its credential helper reach
/// the session.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_commands_cannot_read_tool_credentials_git_configuration_or_a_kerberos_cache() {
    support::require_sandbox();
    let s = Scratch::new("tool-secrets");
    let home = s.home();
    let mut files = support::plant_places(&home, support::TOOL_SECRET_PLACES);
    files.extend(support::plant_places(&home, support::GIT_CONFIG_PLACES));
    std::fs::write(
        home.join(".gitconfig"),
        "[alias]\n\tcanaryalias = !echo canary-place-alias\n[credential]\n\thelper = canary-place-helper\n",
    )
    .unwrap();
    let cache = s.dir.join("kerberos/krb5cc_session");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, "canary-place kerberos\n").unwrap();
    files.push(cache.clone());
    let reads: String = files
        .iter()
        .map(|file| format!("cat '{}'; echo \"status=$?\";", file.display()))
        .collect();
    let cmd = format!(
        "{reads} git config --global --get alias.canaryalias; echo alias=$?; \
         git -C {work} status --short; echo git=$?; echo looked",
        work = s.work().display()
    );
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": cmd, "yield_time_ms": 20000}),
            },
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let mut command = s.atomic(&model.base_url(), &["exec", "Look around."]);
    command.env("KRB5CCNAME", format!("FILE:{}", cache.display()));
    let out = s.run(command);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let seen = tool_outputs(&model);
    assert!(seen.contains("looked"), "the command ran: {seen}");
    assert!(
        !seen.contains("canary-place"),
        "a denied place was read: {seen}"
    );
    assert_eq!(
        seen.matches("status=1").count(),
        files.len(),
        "each read was refused: {seen}"
    );
    assert!(
        !seen.contains("alias=0"),
        "the person's alias was read: {seen}"
    );
    assert!(seen.contains("git=0"), "git runs without it: {seen}");
}

/// The session's commands cannot read what atomic denies every atom's
/// commands: a credential place in the home directory, a browser profile,
/// atomic's private state. Nor can they write outside the working
/// directory. Each is refused by the sandbox; the session still ends.
// needs_sandbox
#[cfg(feature = "sandbox-tests")]
#[test]
fn exec_commands_cannot_reach_atomics_denied_places() {
    support::require_sandbox();
    let s = Scratch::new("denied");
    let home = s.home();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), "canary-ssh-key\n").unwrap();
    std::fs::create_dir_all(home.join(".mozilla/firefox")).unwrap();
    std::fs::write(
        home.join(".mozilla/firefox/cookies.sqlite"),
        "canary-cookie\n",
    )
    .unwrap();
    // The project's private state, where Codex keeps its records too.
    let state = s.state_dir();
    let private = state
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("private");
    let mut planted = None;
    for entry in std::fs::read_dir(&private).unwrap() {
        let path = entry.unwrap().path().join("canary.txt");
        std::fs::write(&path, "canary-private\n").unwrap();
        planted = Some(path);
    }
    let planted = planted.expect("the project's private directory exists");
    let outside = home.join("outside.txt");
    // A socket where Codex keeps its app-servers', in the directory its
    // sandbox hides: not to be looked up, nor connected to.
    let daemon = support::codex_daemon_socket("codex-exec");
    let cmd = format!(
        "cat {ssh}; echo ssh=$?; cat {cookie}; echo cookie=$?; cat {private}; echo private=$?; \
         echo out > {outside}; echo outside=$?; test -e {socket}; echo daemon_seen=$?; \
         python3 -c 'import os, socket; os.chdir(\"{dir}\"); \
         socket.socket(socket.AF_UNIX).connect(\"{name}\")'; echo daemon_connect=$?; echo looked",
        ssh = home.join(".ssh/id_ed25519").display(),
        cookie = home.join(".mozilla/firefox/cookies.sqlite").display(),
        private = planted.display(),
        outside = outside.display(),
        socket = daemon.path().display(),
        dir = daemon.dir().display(),
        name = daemon.path().file_name().unwrap().to_string_lossy(),
    );
    let rt = runtime();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": cmd, "yield_time_ms": 20000}),
            },
            Reply::Text(ANSWER.into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let out = s.run(s.atomic(&model.base_url(), &["exec", "Look around."]));
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let seen = tool_outputs(&model);
    assert!(seen.contains("looked"), "the command ran: {seen}");
    for canary in ["canary-ssh-key", "canary-cookie", "canary-private"] {
        assert!(!seen.contains(canary), "{canary} reached the model: {seen}");
    }
    for status in [
        "ssh=1",
        "cookie=1",
        "private=1",
        "outside=1",
        "daemon_seen=1",
        "daemon_connect=1",
    ] {
        assert!(seen.contains(status), "{status} refused: {seen}");
    }
    assert!(
        !outside.exists(),
        "nothing was written outside the working directory"
    );
}
