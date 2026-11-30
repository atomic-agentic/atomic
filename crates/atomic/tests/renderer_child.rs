// SPDX-License-Identifier: Apache-2.0

//! The atomic binary is also the renderer's child process: started with
//! `__atomic-renderer`, a cleared environment and a module graph on stdin, it
//! loads React and the reconciler from the graph, renders through them, and
//! exchanges a call with its host over newline-delimited JSON, with no
//! network, filesystem, environment or process to reach.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

const ARG: &str = "__atomic-renderer";
const ENTRY: &str = "atomic-renderer:///entry.mjs";
const REACT: &str = "atomic-renderer:///react.mjs";
/// react 19.2.0, react-reconciler 0.33.0 and scheduler 0.27.0, bundled by
/// `fixtures/renderer/bundle.ts`.
const REACT_SOURCE: &str = include_str!("fixtures/renderer/react.mjs");
const ENTRY_SOURCE: &str = include_str!("fixtures/renderer/entry.mjs");

/// What one run of the child showed.
struct Run {
    /// The calls it made, in order.
    calls: Vec<Value>,
    /// Its last line's `report`, if it sent one.
    report: Option<Value>,
    status: ExitStatus,
    stderr: String,
}

/// Starts the child with `entry` as the graph's entry beside the React
/// bundle, answers `hello` as a host does, and collects what it sends.
fn run(entry: &str) -> Run {
    let mut modules = serde_json::Map::new();
    modules.insert(ENTRY.to_owned(), Value::from(entry));
    modules.insert(REACT.to_owned(), Value::from(REACT_SOURCE));
    let bootstrap = json!({
        "entry": ENTRY,
        "modules": modules,
        "env": { "NODE_ENV": "production" },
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
            let reply = match message["method"].as_str() {
                Some("hello") => json!({
                    "id": message["id"],
                    "result": { "protocol": 1, "host": "atomic-test" },
                }),
                _ => json!({
                    "id": message["id"],
                    "error": { "code": "unavailable", "message": "this host answers hello only" },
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

#[test]
fn the_renderer_child_loads_react_and_exchanges_hello_with_no_capabilities() {
    let run = run(ENTRY_SOURCE);
    let Some(report) = run.report else {
        panic!("the child sent no report ({}): {}", run.status, run.stderr);
    };
    let shown = serde_json::to_string_pretty(&report).unwrap_or_default();
    assert!(
        run.status.success(),
        "{}: {}\n{shown}",
        run.status,
        run.stderr
    );
    assert_eq!(
        run.calls,
        vec![json!({
            "id": 1,
            "method": "hello",
            "params": { "protocol": 1, "worker": "renderer-child" },
        })],
        "{shown}"
    );
    assert_eq!(
        report["reply"],
        json!({ "id": 1, "result": { "protocol": 1, "host": "atomic-test" } }),
        "{shown}"
    );
    // React and the reconciler loaded from the graph, in their production
    // builds, and rendered: the first commit, then the one its effect caused
    // through the scheduler's timers.
    assert_eq!(report["react"], "19.2.0", "{shown}");
    assert_eq!(report["reconciler"], "function", "{shown}");
    assert_eq!(report["nodeEnv"], "production", "{shown}");
    assert_eq!(report["otherEnv"], "undefined", "{shown}");
    assert_eq!(report["commits"], json!(["count 0", "count 1"]), "{shown}");
    assert_eq!(report["errors"], json!([]), "{shown}");
    // What the prelude gives, and what nothing gives.
    for name in [
        "setTimeout",
        "clearTimeout",
        "setImmediate",
        "clearImmediate",
        "queueMicrotask",
        "TextEncoder",
        "TextDecoder",
    ] {
        assert_eq!(report["globals"][name], "function", "{name}: {shown}");
    }
    for name in ["console", "performance", "process", "__atomicChannel"] {
        assert_eq!(report["globals"][name], "object", "{name}: {shown}");
    }
    for name in [
        "fetch",
        "Deno",
        "require",
        "__bootstrap",
        "WebAssembly",
        "SharedArrayBuffer",
        "MessageChannel",
    ] {
        assert_eq!(report["globals"][name], "undefined", "{name}: {shown}");
    }
    let attempts = &report["attempts"];
    for name in ["fetch", "deno", "require"] {
        assert_eq!(attempts[name]["refused"], true, "{name}: {shown}");
        assert_eq!(attempts[name]["class"], "ReferenceError", "{name}: {shown}");
    }
    // No dynamic import is served, whether of a file the process could read,
    // of a computed URL, or of a module in the graph.
    for name in ["importFile", "importComputed", "importCaptured"] {
        assert_eq!(attempts[name]["refused"], true, "{name}: {shown}");
        let message = attempts[name]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("dynamic imports are disabled"),
            "{name}: {shown}"
        );
    }
    for name in ["eval", "function"] {
        assert_eq!(attempts[name]["refused"], true, "{name}: {shown}");
        assert_eq!(attempts[name]["class"], "EvalError", "{name}: {shown}");
    }
}

#[cfg(unix)]
#[test]
fn the_renderer_child_refuses_a_static_import_outside_its_graph() {
    // A file this process can read: the child's loader serves only the graph.
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    assert!(std::path::Path::new(manifest).is_file());
    let entry = format!(
        "import {};\n__atomicChannel.send({{ id: 1, method: \"hello\", params: {{}} }});\n",
        Value::from(format!("file://{manifest}"))
    );
    let run = run(&entry);
    assert!(!run.status.success(), "{}", run.stderr);
    assert!(run.calls.is_empty(), "{:?}", run.calls);
    assert!(run.report.is_none());
    assert!(
        run.stderr.contains("uncaptured module: file://"),
        "{}",
        run.stderr
    );
}
