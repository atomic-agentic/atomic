// SPDX-License-Identifier: Apache-2.0

use atomic_core::{
    renderer_child::CHILD_ARG,
    renderer_parent::{RendererTransport, Termination, spawn_prepared},
};
use serde_json::{Value, json};
use std::io;
use std::process::{Command, ExitStatus};
use std::time::Duration;
use tokio::time::Instant;

const REACT: &str = "atomic-renderer:///react.mjs";
/// React 19.2.0, react-reconciler 0.33.0 and scheduler 0.27.0 bundled by `bundle.ts`.
const REACT_SOURCE: &str = include_str!("react.mjs");
const TIME_LIMIT: Duration = Duration::from_secs(120);

pub(crate) struct Run {
    pub(crate) calls: Vec<Value>,
    pub(crate) report: Option<Value>,
    pub(crate) status: ExitStatus,
    pub(crate) stderr: String,
}

/// The shared test boundary. Production must prepare its own confined command.
pub(crate) async fn spawn_graph(
    entry: &str,
    mut modules: serde_json::Map<String, Value>,
    env: Value,
) -> io::Result<RendererTransport> {
    modules.insert(REACT.to_owned(), Value::from(REACT_SOURCE));
    let bootstrap = json!({
        "entry": entry,
        "modules": modules,
        "env": env,
    });
    spawn_bootstrap(&bootstrap).await
}

pub(crate) async fn spawn_bootstrap(
    bootstrap: &impl serde::Serialize,
) -> io::Result<RendererTransport> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_atomic"));
    command
        .arg(CHILD_ARG)
        .env_clear()
        .current_dir(env!("CARGO_TARGET_TMPDIR"));
    spawn_prepared(command, bootstrap, TIME_LIMIT).await
}

pub(crate) fn run_graph(
    entry: &str,
    modules: serde_json::Map<String, Value>,
    env: Value,
    mut answer: impl FnMut(&Value) -> Result<Value, (&'static str, &'static str)> + Send + 'static,
) -> Run {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test transport runtime");
    let (exchange, exit) = runtime.block_on(async move {
        let deadline = Instant::now() + TIME_LIMIT;
        let RendererTransport {
            process,
            mut writer,
            mut reader,
        } = spawn_graph(entry, modules, env)
            .await
            .expect("the renderer child accepts the bootstrap");
        let mut calls = Vec::new();
        let mut report = None;
        let exchange = async move {
            while let Some(frame) = reader.receive().await? {
                let message: Value = serde_json::from_str(&frame)?;
                if let Some(found) = message.get("report") {
                    report = Some(found.clone());
                    break;
                }

                // Some fixture handlers block on a different, existing async runtime.
                let handler = tokio::task::spawn_blocking(move || {
                    let result = answer(&message);
                    (answer, message, result)
                });
                let (returned, message, result) = tokio::time::timeout_at(deadline, handler)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "renderer host handler timed out"))?
                    .map_err(io::Error::other)?;
                answer = returned;
                let id = message["id"].clone();
                let reply = match result {
                    Ok(result) => json!({ "id": id, "result": result }),
                    Err((code, reason)) => json!({
                        "id": id,
                        "error": { "code": code, "message": reason },
                    }),
                };
                calls.push(message);
                let sent = match writer.send(&reply).await {
                    Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                        writer.send(&json!({
                            "id": id,
                            "error": { "code": "unavailable", "message": "renderer reply exceeds its byte limit" },
                        })).await
                    }
                    other => other,
                };
                match sent {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
                    Err(error) => return Err(error),
                }
            }
            Ok((calls, report))
        }.await;
        if exchange.is_err() {
            process.cancel();
        }
        let exit = process.wait().await.expect("the renderer child is reaped");
        (exchange, exit)
    });
    // A timed-out fixture handler may still occupy a blocking thread. The child
    // has been reaped, and dropping this runtime should not wait for that handler.
    runtime.shutdown_background();
    assert_ne!(
        exit.termination,
        Termination::TimedOut,
        "the renderer child did not finish: {}",
        exit.stderr,
    );
    let (calls, report) = exchange.unwrap_or_else(|error| {
        panic!("renderer channel failed: {error}\n{}", exit.stderr);
    });
    Run {
        calls,
        report,
        status: exit.status,
        stderr: exit.stderr,
    }
}
