// SPDX-License-Identifier: Apache-2.0
//! Exercise Durare recovery for two named requests supplied in different orders.
//! The fixture orders a complete request batch before constructing durable steps.

#![cfg(unix)]

use atomic_durable::{DurableError, DurableRuntime, Durare, RunStatus, WorkflowContext};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const WORKFLOW: &str = "renderer-named-requests";
const RUN: &str = "renderer-bead";
const LEFT: &str = "read.left";
const RIGHT: &str = "read.right";
const CHECKPOINT: &str = "checkpoint:after:read.left";

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn worker(path: &Path, role: &str, failpoint: Option<&str>) -> Output {
    let mut command = Command::new(std::env::current_exe().expect("this test executable"));
    command
        .args([
            "--exact",
            "renderer_checkpoint_worker",
            "--ignored",
            "--nocapture",
        ])
        .env("ATOMIC_TEST_RENDERER_RECOVERY_DIR", path)
        .env("ATOMIC_TEST_RENDERER_RECOVERY_ROLE", role)
        .env_remove("ATOMIC_FAILPOINT")
        .env_remove("ATOMIC_FAILPOINT_LOG")
        .env_remove("ATOMIC_FAILPOINT_PANIC")
        .stdin(Stdio::null());
    if let Some(failpoint) = failpoint {
        command.env("ATOMIC_FAILPOINT", failpoint);
    }
    command.output().expect("run recovery worker")
}

#[tokio::test]
async fn reordered_requests_reuse_the_durare_checkpoint_after_process_death() {
    let path = std::env::temp_dir().join(format!(
        "atomic-renderer-recovery-{:016x}",
        getrandom::u64().expect("scratch directory nonce")
    ));
    fs::create_dir(&path).expect("create isolated recovery directory");
    let scratch = Scratch(path);
    let ledger = scratch.0.join("executions");
    let first = worker(&scratch.0, "start", Some(CHECKPOINT));
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert_eq!(first.status.signal(), Some(libc::SIGKILL), "{stderr}");
    let expected = format!("failpoint {CHECKPOINT}: killing the process");
    assert!(stderr.lines().any(|line| line == expected), "{stderr}");
    assert_eq!(
        fs::read_to_string(&ledger).expect("first execution"),
        "start:read.left\n"
    );

    let inspector = Durare::sqlite(&scratch.0.join("bead.sqlite"))
        .await
        .expect("open the crashed workflow's database");
    assert_eq!(
        inspector.status(RUN).await.expect("crashed status"),
        Some(RunStatus::Pending)
    );
    let checkpoint = inspector.steps(RUN).await.expect("committed checkpoint");
    assert_eq!(checkpoint.len(), 1);
    assert_eq!(checkpoint[0].name, LEFT);
    assert_eq!(checkpoint[0].output, Some(json!(11)));
    assert_eq!(checkpoint[0].error, None);
    drop(inspector);

    let second = worker(&scratch.0, "recover", None);
    assert!(
        second.status.success(),
        "recovery worker: {}\nstdout: {}\nstderr: {}",
        second.status,
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        fs::read_to_string(&ledger).expect("executions across both workers"),
        "start:read.left\nrecover:read.right\n"
    );

    let inspector = Durare::sqlite(&scratch.0.join("bead.sqlite"))
        .await
        .expect("read recovered workflow");
    assert_eq!(
        inspector.status(RUN).await.expect("terminal status"),
        Some(RunStatus::Succeeded)
    );
    let recovered = inspector.steps(RUN).await.expect("recovered checkpoints");
    assert_eq!(recovered.len(), 2);
    assert_eq!(&recovered[..1], checkpoint.as_slice());
    assert_eq!(recovered[1].name, RIGHT);
    assert_eq!(recovered[1].output, Some(json!(29)));
    assert_eq!(recovered[1].error, None);
}

#[tokio::test]
#[ignore = "process worker for reordered_requests_reuse_the_durare_checkpoint_after_process_death"]
async fn renderer_checkpoint_worker() {
    let path = PathBuf::from(
        std::env::var_os("ATOMIC_TEST_RENDERER_RECOVERY_DIR").expect("recovery directory"),
    );
    let role = std::env::var("ATOMIC_TEST_RENDERER_RECOVERY_ROLE").expect("worker role");
    let (role, arrival) = match role.as_str() {
        "start" => ("start", [(LEFT, 11), (RIGHT, 29)]),
        // Reversal tests construction order. A different body result makes any rerun visible.
        "recover" => ("recover", [(RIGHT, 29), (LEFT, 99)]),
        _ => panic!("unknown recovery worker role: {role}"),
    };

    tokio::time::timeout(Duration::from_secs(20), async move {
        let mut runtime = Durare::sqlite(&path.join("bead.sqlite"))
            .await
            .expect("open runtime");
        let ledger = path.join("executions");
        runtime.register(WORKFLOW, move |ctx, (): ()| {
            let ledger = ledger.clone();
            async move {
                let mut output = BTreeMap::new();
                // Durare assigns positions when steps are constructed, so normalize the batch first.
                for (name, response) in BTreeMap::from(arrival) {
                    let ledger = ledger.clone();
                    let value = ctx
                        .step(name, move |_| async move {
                            let record = || -> std::io::Result<()> {
                                let mut file =
                                    OpenOptions::new().create(true).append(true).open(ledger)?;
                                writeln!(file, "{role}:{name}")?;
                                file.sync_all()
                            };
                            record().map_err(|error| {
                                DurableError::Engine(format!("record execution: {error}"))
                            })?;
                            Ok(response)
                        })
                        .await?;
                    output.insert(name.to_owned(), value);
                }
                Ok(output)
            }
        });
        runtime.launch().await.expect("launch runtime");
        if role == "start" {
            runtime.start(WORKFLOW, RUN, ()).await.expect("start bead");
        } else {
            assert_eq!(runtime.recover().await.expect("recover bead"), 1);
        }
        let output = runtime
            .result::<BTreeMap<String, i32>>(RUN)
            .await
            .expect("bead output");
        assert_eq!(
            output,
            BTreeMap::from([(LEFT.to_owned(), 11), (RIGHT.to_owned(), 29)])
        );
        runtime
            .shutdown(Duration::from_secs(3))
            .await
            .expect("shut down runtime");
    })
    .await
    .expect("recovery worker timed out");
}
