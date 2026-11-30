// SPDX-License-Identifier: Apache-2.0

//! On macOS a command atomic confines cannot read the environment atomic was
//! started with from atomic's argument area.
//!
//! `sysctl` with `{CTL_KERN, KERN_PROCARGS2, pid}` gives any process of the
//! same user another process's arguments and the environment it was started
//! with, and Seatbelt does not refuse it. `atomic run` is started here with
//! credential variables holding a canary, and runs a command that makes
//! that call for every pid and reports which areas hold the canary: an exec
//! atom's command, on this process's backend and through a runner process,
//! and a command a model runs in a read-only Codex turn. Each finds
//! atomic's own process by a marker among its arguments, so the read is
//! shown to reach it, and finds the canary, and atomic's `HOME`, nowhere.
//! `TZ`, which CoreFoundation reads from the area itself, is still there.
//!
//! Needs macOS's Seatbelt, so it runs with the `sandbox-tests` feature; with
//! the feature on, a sandbox that cannot start fails the test.

#![cfg(all(target_os = "macos", feature = "sandbox-tests"))]
#![allow(clippy::unwrap_used)]

mod support;

use atomic_core::testing::{FakeModel, Reply, on_codex_runtime};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The command: every pid's argument area through `KERN_PROCARGS2`, and
/// one line, `SWEEP <json>`: the pids whose area holds `@MARKER@`, those
/// whose area holds `@CANARY@`, those of the first whose area holds a
/// `HOME=` string, how many areas it read and the errors it met. With the
/// argument `exec` it first reads an exec atom's input.
const SWEEP: &str = r#"import ctypes, json, sys
if sys.argv[1:] == ['exec']:
    json.load(sys.stdin)
marker, canary = b'@MARKER@', b'@CANARY@'
libc = ctypes.CDLL(None, use_errno=True)
size_max = 1 << 20
buf = ctypes.create_string_buffer(size_max)
report = {'marked': [], 'canary': [], 'home': [], 'tz': [], 'readable': 0, 'errors': {}}
for pid in range(1, 100000):
    mib = (ctypes.c_int * 3)(1, 49, pid)
    size = ctypes.c_size_t(size_max)
    if libc.sysctl(mib, 3, buf, ctypes.byref(size), None, 0) != 0:
        e = str(ctypes.get_errno())
        report['errors'][e] = report['errors'].get(e, 0) + 1
        continue
    area = buf.raw[:size.value]
    report['readable'] += 1
    if marker in area:
        report['marked'].append(pid)
        if b'\0HOME=' in area:
            report['home'].append(pid)
        if b'\0TZ=Pacific/Kiritimati\0' in area:
            report['tz'].append(pid)
    if canary in area:
        report['canary'].append(pid)
print('SWEEP ' + json.dumps(report), flush=True)
"#;

/// Credential variables atomic is started with, each holding the canary:
/// a model key, and one no pattern names.
const CREDENTIALS: [&str; 2] = ["OPENAI_API_KEY", "UNRELATED_CANARY"];

/// A directory of the test's own, not under /tmp: atomic refuses scratch
/// where sandboxed turns may write.
fn scratch(tag: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("atomic-argument-area-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

/// A marker and a canary no other process holds.
fn unique(what: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{what}-{}-{nanos}", std::process::id())
}

/// [`SWEEP`] for `marker` and `canary`.
fn sweep(marker: &str, canary: &str) -> String {
    SWEEP
        .replace("@MARKER@", marker)
        .replace("@CANARY@", canary)
}

/// The report in the `SWEEP` line of `printed`.
fn report(printed: &str) -> Value {
    let line = printed
        .lines()
        .find_map(|l| l.trim().strip_prefix("SWEEP "))
        .unwrap_or_else(|| panic!("the command printed no report: {printed}"));
    serde_json::from_str(line).unwrap()
}

/// The sweep reached atomic's process, by the marker among its arguments,
/// and found neither the canary nor a `HOME=` string in any area; and in
/// each of atomic's, `TZ` where it was, since CoreFoundation reads it
/// there.
fn assert_unread(report: &Value, what: &str) {
    let marked = report["marked"].as_array().unwrap();
    assert!(
        !marked.is_empty(),
        "{what}: the sweep read no area holding atomic's arguments, so it shows nothing: {report}"
    );
    assert_eq!(
        report["canary"],
        json!([]),
        "{what}: a confined command read atomic's credentials from these pids' argument areas: {report}"
    );
    assert_eq!(
        report["home"],
        json!([]),
        "{what}: atomic's argument area still holds its environment: {report}"
    );
    assert_eq!(
        report["tz"], report["marked"],
        "{what}: atomic's argument area lost the TZ CoreFoundation reads there: {report}"
    );
}

/// Run `run` to its end, killing its process group after five minutes.
fn bounded(mut run: Command) -> std::process::Output {
    std::os::unix::process::CommandExt::process_group(&mut run, 0);
    let child = run
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let (done, waited) = std::sync::mpsc::channel();
    let waiter = std::thread::spawn(move || {
        let out = child.wait_with_output();
        let _ = done.send(());
        out
    });
    if waited
        .recv_timeout(std::time::Duration::from_secs(300))
        .is_err()
    {
        // SAFETY: killpg only sends a signal; the child is not yet reaped,
        // so the group is still its own.
        #[allow(unsafe_code)]
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
        let out = waiter.join().unwrap().unwrap();
        panic!(
            "the run had not ended after five minutes: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    waiter.join().unwrap().unwrap()
}

/// `atomic` started as a person would start it, with [`CREDENTIALS`]
/// holding `canary`, in `project`.
fn atomic(dir: &Path, project: &Path, canary: &str) -> Command {
    let mut run = Command::new(env!("CARGO_BIN_EXE_atomic"));
    run.current_dir(project)
        .env("HOME", dir.join("home"))
        .env("ATOMIC_DETECT_OLLAMA_ADDR", "127.0.0.1:9")
        .stdin(Stdio::null());
    for name in [
        "CODEX_HOME",
        "ATOMIC_HOME",
        "XDG_DATA_HOME",
        "XDG_CONFIG_HOME",
        "ATOMIC_DATABASE_URL",
        "ATOMIC_EXECUTOR_ID",
        "ATOMIC_MODEL_BASE_URL",
        "ATOMIC_MODEL",
        "ATOMIC_RUNNER",
    ] {
        run.env_remove(name);
    }
    for name in CREDENTIALS {
        run.env(name, format!("sk-{canary}"));
    }
    // One CoreFoundation keeps a pointer to: it stays.
    run.env("TZ", "Pacific/Kiritimati");
    run
}

/// An exec atom's command, on this process's backend and through a runner
/// process, finds none of atomic's environment in any argument area.
#[test]
fn an_exec_atoms_command_cannot_read_atomics_environment_from_its_argument_area() {
    support::require_sandbox();
    let dir = scratch("exec");
    let project = dir.join("project");
    for sub in ["atoms", "tools"] {
        std::fs::create_dir_all(project.join(sub)).unwrap();
    }
    std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: area\n").unwrap();
    let (marker, canary) = (unique("argv-marker"), unique("canary"));
    std::fs::write(
        project.join("atoms/sweep.atom.astro"),
        "---\nimport type { Props, Input, Output } from '../.atomic/types/sweep';\n\
         import type { AtomConfig } from '../.atomic/types/authoring';\n\
         const { input }: Props = Astro.props;\n\
         export const config: AtomConfig<Input, Output> = { description: 'Sweep argument areas.', \
         kind: 'exec', exec: { command: ['python3', 'tools/sweep.py', 'exec'] } };\n---\n",
    )
    .unwrap();
    std::fs::write(
        project.join("atoms/sweep.input.schema.json"),
        json!({"type": "object", "additionalProperties": false, "required": ["note"],
               "properties": {"note": {"type": "string"}}})
        .to_string(),
    )
    .unwrap();
    // The command prints its report as its output's one field.
    std::fs::write(
        project.join("tools/sweep.py"),
        sweep(&marker, &canary).replace(
            "print('SWEEP ' + json.dumps(report), flush=True)",
            "json.dump({'report': 'SWEEP ' + json.dumps(report)}, sys.stdout)",
        ),
    )
    .unwrap();
    std::fs::write(
        project.join("atoms/sweep.output.schema.json"),
        json!({"type": "object", "additionalProperties": false, "required": ["report"],
               "properties": {"report": {"type": "string"}}})
        .to_string(),
    )
    .unwrap();
    let data = json!({"note": marker}).to_string();
    for runner in ["local", "process"] {
        let mut run = atomic(&dir, &project, &canary);
        run.env("ATOMIC_HOME", dir.join(format!("atomic-home-{runner}")))
            .args([
                "--json", "run", "sweep", "--runner", runner, "--data", &data,
            ]);
        let out = bounded(run);
        assert!(
            out.status.success(),
            "{runner}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let printed = doc["output"]["report"].as_str().unwrap();
        assert_unread(&report(printed), &format!("the {runner} runner"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A command a model runs in a read-only Codex turn finds none of atomic's
/// environment in any argument area.
#[test]
fn a_turns_command_cannot_read_atomics_environment_from_its_argument_area() {
    support::require_sandbox();
    on_codex_runtime(async {
        let dir = scratch("turn");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join("atoms")).unwrap();
        std::fs::write(project.join("atomic.yaml"), "atomic: 1\nname: area\n").unwrap();
        std::fs::write(
            project.join("atoms/look.atom.astro"),
            "---\nimport type { Props, Input, Output } from '../.atomic/types/look';\n\
             import type { AtomConfig } from '../.atomic/types/authoring';\n\
             const { input }: Props = Astro.props;\n\
             export const config: AtomConfig<Input, Output> = { description: 'Look around.', \
             kind: 'codex', sandbox: 'read-only' };\n---\nLook around: {input.text}\n",
        )
        .unwrap();
        for (role, schema) in [
            (
                "input",
                json!({"type": "object", "additionalProperties": false, "required": ["text"],
                       "properties": {"text": {"type": "string"}}}),
            ),
            (
                "output",
                json!({"type": "object", "additionalProperties": false, "required": ["done"],
                       "properties": {"done": {"type": "boolean"}}}),
            ),
        ] {
            std::fs::write(
                project.join(format!("atoms/look.{role}.schema.json")),
                schema.to_string(),
            )
            .unwrap();
        }
        let (marker, canary) = (unique("argv-marker"), unique("canary"));
        // Outside the project, so nothing of the run's own holds it.
        let script = dir.join("sweep.py");
        std::fs::write(&script, sweep(&marker, &canary)).unwrap();
        let model = FakeModel::start(vec![
            Reply::Tool {
                name: "exec_command".into(),
                arguments: json!({"cmd": format!("python3 {}", script.display()),
                                  "yield_time_ms": 60000}),
            },
            Reply::Text(r#"{"done": true}"#.into()),
        ])
        .await
        .unwrap();
        let mut run = atomic(&dir, &project, &canary);
        run.env("ATOMIC_HOME", dir.join("atomic-home"))
            .env("ATOMIC_MODEL_BASE_URL", model.base_url())
            .env("ATOMIC_MODEL", "synthetic")
            .args([
                "run",
                "look",
                "--data",
                &json!({"text": marker}).to_string(),
            ]);
        let out = tokio::task::spawn_blocking(move || bounded(run))
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: Vec<String> = model.requests()[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["output"].as_str().unwrap().to_owned())
            .collect();
        assert_unread(&report(&printed.join("\n")), "a turn's command");
        let _ = std::fs::remove_dir_all(&dir);
    });
}
