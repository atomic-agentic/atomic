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
    run_graph(ENTRY, modules, |call| match call["method"].as_str() {
        Some("hello") => Ok(json!({ "protocol": 1, "host": "atomic-test" })),
        _ => Err("this host answers hello only"),
    })
}

/// Starts the child with `modules` and the React bundle as its graph, answers
/// each call it makes with `answer` (a result, or the message of an
/// `unavailable` error), and collects what it sends.
fn run_graph(
    entry: &str,
    mut modules: serde_json::Map<String, Value>,
    mut answer: impl FnMut(&Value) -> Result<Value, &'static str> + Send + 'static,
) -> Run {
    modules.insert(REACT.to_owned(), Value::from(REACT_SOURCE));
    let bootstrap = json!({
        "entry": entry,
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
            let reply = match answer(&message) {
                Ok(result) => json!({ "id": message["id"], "result": result }),
                Err(reason) => json!({
                    "id": message["id"],
                    "error": { "code": "unavailable", "message": reason },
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

/// The renderer package (`atomal/src`) and a small agent, transpiled by
/// `fixtures/renderer/bundle.ts`, as `{"entry": …, "modules": {…}}`.
const RENDERER_GRAPH: &str = include_str!("fixtures/renderer/renderer-graph.json");

/// A scripted host, as the renderer's own fake host answers: an empty journal
/// at epoch 1 that records what the renderer appends, and an effect ledger
/// that takes every proposal as new.
#[derive(Default)]
struct ScriptedHost {
    entries: Vec<Value>,
}

impl ScriptedHost {
    fn answer(&mut self, call: &Value) -> Result<Value, &'static str> {
        let params = &call["params"];
        match call["method"].as_str() {
            Some("hello") => Ok(json!({ "protocol": 1, "host": "atomic-test" })),
            Some("fold") => {
                let after = params["after"].as_u64().unwrap_or(0);
                let newer: Vec<Value> = self
                    .entries
                    .iter()
                    .filter(|entry| entry["seq"].as_u64().unwrap_or(0) > after)
                    .cloned()
                    .collect();
                Ok(json!({
                    "journal": params["journal"],
                    "epoch": 1,
                    "head": self.entries.len(),
                    "entries": newer,
                }))
            }
            Some("append") => {
                let mut recorded = Vec::new();
                for sent in params["entries"].as_array().into_iter().flatten() {
                    let mut entry = json!({
                        "journal": params["journal"],
                        "seq": self.entries.len() + 1,
                        "key": sent["key"],
                        "kind": sent["kind"],
                        "payload": sent["payload"],
                        "epoch": params["epoch"],
                    });
                    if let Some(answers) = sent.get("answers") {
                        entry["answers"] = answers.clone();
                    }
                    self.entries.push(entry.clone());
                    recorded.push(json!({ "entry": entry, "existing": false }));
                }
                Ok(json!({ "entries": recorded }))
            }
            Some("propose") => Ok(json!({
                "status": "new",
                "stage": "proposed",
                "operationId": "op-1",
            })),
            Some("hold") => Ok(json!({
                "stage": if params["held"] == true { "held" } else { "proposed" },
            })),
            _ => Err("the scripted host does not serve this method"),
        }
    }
}

/// A call as "method" for most, and "append kind key" for an append of one
/// entry, with the key's names joined by "/".
fn shape(call: &Value) -> String {
    let method = call["method"].as_str().unwrap_or_default();
    let key = |key: &Value| {
        key.as_array()
            .into_iter()
            .flatten()
            .filter_map(|segment| segment["name"].as_str())
            .collect::<Vec<_>>()
            .join("/")
    };
    match method {
        "append" => call["params"]["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| {
                format!(
                    "append {} {}",
                    entry["kind"].as_str().unwrap_or_default(),
                    key(&entry["key"])
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
        "propose" | "hold" => format!("{method} {}", key(&call["params"]["key"])),
        _ => method.to_owned(),
    }
}

#[test]
fn the_renderer_package_runs_an_agent_in_the_child_against_a_scripted_host() {
    let graph: Value = serde_json::from_str(RENDERER_GRAPH).expect("the renderer graph is JSON");
    let entry = graph["entry"].as_str().expect("an entry");
    let modules = graph["modules"].as_object().expect("modules").clone();
    let mut host = ScriptedHost::default();
    let run = run_graph(entry, modules, move |call| host.answer(call));
    let calls: Vec<String> = run.calls.iter().map(shape).collect();
    let Some(report) = run.report else {
        panic!(
            "the child sent no report ({}): {}\n{calls:#?}",
            run.status, run.stderr
        );
    };
    let shown = format!(
        "{calls:#?}\n{}\n{}",
        serde_json::to_string_pretty(&report).unwrap_or_default(),
        run.stderr
    );
    assert!(run.status.success(), "{}: {shown}", run.status);
    assert_eq!(report["uncaught"], json!([]), "{shown}");
    assert_eq!(report["storeErrors"], json!([]), "{shown}");
    assert_eq!(report["issues"], json!([]), "{shown}");
    assert_eq!(
        report["settled"],
        json!({ "status": "done", "output": { "loaded": 42 } }),
        "{shown}"
    );
    // Negotiation and recovery first. The effect sits beside the read in a
    // scope the read suspends: it renders before the read's result exists but
    // does not commit, so nothing is proposed for it until the result is
    // appended and the scope commits. The scope's result, the delivery of its
    // onDone (which set the agent's state) and the journal's settlement follow.
    // The effect is held when the settled scope's content is removed.
    let journal = "renderer-child";
    let expected = [
        "hello".to_owned(),
        "fold".to_owned(),
        format!("append read {journal}/work/load"),
        format!("propose {journal}/work/send"),
        format!("append settle {journal}/work/$settle"),
        format!("append delivery {journal}/work/$settle"),
        format!("append settle {journal}/$settle"),
        format!("hold {journal}/work/send"),
    ];
    assert_eq!(calls, expected, "{shown}");
    let propose = &run.calls[3]["params"];
    assert_eq!(propose["input"], json!({ "value": 1 }), "{shown}");
    assert_eq!(
        propose["tool"],
        json!({ "name": "sink", "binding": { "channel": "renderer-child" } }),
        "{shown}"
    );
    // The delivery answers the scope's settlement, and carries the state its
    // callback set.
    let delivery = &run.calls[5]["params"]["entries"][0];
    assert_eq!(delivery["answers"], 2, "{shown}");
    assert_eq!(delivery["payload"]["sets"][0]["value"], 42, "{shown}");
}
