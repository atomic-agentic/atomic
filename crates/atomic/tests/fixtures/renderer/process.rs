// SPDX-License-Identifier: Apache-2.0

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

const ARG: &str = "__atomic-renderer";
const REACT: &str = "atomic-renderer:///react.mjs";
/// React 19.2.0, react-reconciler 0.33.0 and scheduler 0.27.0 bundled by `bundle.ts`.
const REACT_SOURCE: &str = include_str!("react.mjs");

pub(crate) struct Run {
    pub(crate) calls: Vec<Value>,
    pub(crate) report: Option<Value>,
    pub(crate) status: ExitStatus,
    pub(crate) stderr: String,
}

/// Starts the child with `modules` and the React bundle as its graph, answers
/// each call with a result or a host error, and collects what it sends.
pub(crate) fn run_graph(
    entry: &str,
    mut modules: serde_json::Map<String, Value>,
    env: Value,
    mut answer: impl FnMut(&Value) -> Result<Value, (&'static str, &'static str)> + Send + 'static,
) -> Run {
    modules.insert(REACT.to_owned(), Value::from(REACT_SOURCE));
    let bootstrap = json!({
        "entry": entry,
        "modules": modules,
        "env": env,
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_atomic"))
        .arg(ARG)
        .env_clear()
        .current_dir(env!("CARGO_TARGET_TMPDIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the renderer child starts");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut calls = Vec::new();
        let mut report = None;
        // A child that fails to load the graph may exit before it reads
        // the bootstrap, so a failed write is not an error here.
        let _ = writeln!(stdin, "{bootstrap}").and_then(|()| stdin.flush());
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let message: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("the child sent a line that is not JSON ({e}): {line}"));
            if let Some(found) = message.get("report") {
                report = Some(found.clone());
                break;
            }
            let reply = match answer(&message) {
                Ok(result) => json!({ "id": message["id"], "result": result }),
                Err((code, reason)) => json!({
                    "id": message["id"],
                    "error": { "code": code, "message": reason },
                }),
            };
            calls.push(message);
            if writeln!(stdin, "{reply}")
                .and_then(|()| stdin.flush())
                .is_err()
            {
                break;
            }
        }
        drop(stdin);
        let _ = done.send((calls, report));
    });
    let Ok((calls, report)) = finished.recv_timeout(Duration::from_secs(120)) else {
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "the renderer child did not finish: {}",
            errors.join().unwrap_or_default()
        );
    };
    let status = child.wait().expect("the renderer child exits");
    Run {
        calls,
        report,
        status,
        stderr: errors.join().unwrap_or_default(),
    }
}
