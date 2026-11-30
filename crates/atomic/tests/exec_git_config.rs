// SPDX-License-Identifier: Apache-2.0

//! An `atomic exec` session's git runs with the person's global git
//! configuration denied to it, on Linux and macOS alike: atomic gives its
//! commands `GIT_CONFIG_GLOBAL=/dev/null`, so git reads no global
//! configuration rather than failing on the denied one. (macOS's Seatbelt
//! refuses the denied file with an error git does not pass over, where
//! bubblewrap's gives one it does.) The person's alias and credential helper
//! do not reach the session.
//!
//! Needs bubblewrap and unprivileged user namespaces on Linux, and Seatbelt
//! on macOS, so it runs with the `sandbox-tests` feature; with the feature
//! on, a sandbox that cannot start fails the test.

#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "sandbox-tests"
))]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::testing::{FakeModel, Reply};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// How long one `atomic exec` may take before the test kills it.
const RUN_LIMIT: Duration = Duration::from_secs(180);

/// The scratch directory `name`: `work`, a git repository of its own, and
/// a home directory and atomic home of the test's own.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("exec-git-config")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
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
    std::fs::canonicalize(dir).unwrap()
}

/// `atomic exec` in `dir/work`, with its own home and atomic home, atomic's
/// endpoint at `model_url`, and every proxy at a closed port on loopback.
fn atomic(dir: &Path, model_url: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_atomic"));
    c.args(["exec", "Look around."])
        .current_dir(dir.join("work"))
        .env("HOME", dir.join("home"))
        .env("XDG_DATA_HOME", dir.join("atomic-home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
        .env("ATOMIC_MODEL_BASE_URL", model_url)
        .env("ATOMIC_MODEL", "synthetic")
        .env("RUST_LOG", "error")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in [
        "CODEX_HOME",
        "CODEX_SQLITE_HOME",
        "CODEX_EXEC_SERVER_URL",
        "OPENAI_API_KEY",
        "ATOMIC_HOME",
        "ATOMIC_DATABASE_URL",
        "ATOMIC_EXECUTOR_ID",
        "ATOMIC_MODEL_API_KEY_ENV",
        "GIT_CONFIG_GLOBAL",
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
fn run(mut command: Command) -> Output {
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

#[test]
fn a_sessions_git_runs_without_the_persons_global_configuration() {
    support::require_sandbox();
    let dir = scratch("session");
    std::fs::write(
        dir.join("home/.gitconfig"),
        "[alias]\n\tcanaryalias = !echo canary-git-alias\n[credential]\n\thelper = canary-git-helper\n",
    )
    .unwrap();
    let cmd = format!(
        "git -C {work} status --short; echo git=$?; echo \"gcg=$GIT_CONFIG_GLOBAL\"; \
         git config --global --get alias.canaryalias; echo alias=$?; echo looked",
        work = dir.join("work").display()
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let model = rt
        .block_on(FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: serde_json::json!({"cmd": cmd, "yield_time_ms": 20000}),
            },
            Reply::Text("Done.".into()),
            Reply::Text("A title".into()),
        ]))
        .unwrap();
    let out = run(atomic(&dir, &model.base_url()));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = model
        .requests()
        .iter()
        .flat_map(|r| r["input"].as_array().cloned().unwrap_or_default())
        .filter(|item| item["type"] == "function_call_output")
        .map(|item| item["output"].to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(seen.contains("looked"), "the command ran: {seen}");
    assert!(seen.contains("git=0"), "git ran: {seen}");
    assert!(
        seen.contains("gcg=/dev/null"),
        "no global configuration: {seen}"
    );
    assert!(
        !seen.contains("canary-git"),
        "the person's configuration was read: {seen}"
    );
    assert!(
        !seen.contains("alias=0"),
        "the person's alias was read: {seen}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
