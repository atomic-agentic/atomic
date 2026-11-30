// SPDX-License-Identifier: Apache-2.0
//! Drive two fresh native React renderers through the same Durare journal.
//! The first Durare worker dies after committing a read and before host acknowledgement.

#![cfg(unix)]

#[path = "fixtures/renderer/process.rs"]
mod process;

use atomic_durable::{
    DurableError, DurableRuntime, Durare, RunStatus, StepRecord, WorkflowContext,
};
use atomic_graph::{
    sqlite::SqliteStore,
    store::{Actor, Draft, GraphStore, Lease},
    transactional_claim,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

const RUN: &str = "renderer-recovery";
const TOPIC: &str = "renderer-append-input";
const ADMIT: &str = "renderer-append";
const CHECKPOINT: &str = "checkpoint:after:renderer-append";
const ENTRY: &str = "atomic-renderer:///durare-recovery.mjs";
const WAIT: Duration = Duration::from_secs(30);
const LEASE_TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
struct Request {
    receipt: String,
    lease: Lease,
    entries: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Recorded {
    entry: Value,
    existing: bool,
}

#[derive(Serialize, Deserialize)]
struct Admission {
    receipt: String,
    // A refused write has a replayable reply but no journal entries.
    entries: Option<Vec<Recorded>>,
}

impl Admission {
    fn into_entries(self) -> impl Iterator<Item = Value> {
        self.entries
            .into_iter()
            .flatten()
            .filter_map(|record| (!record.existing).then_some(record.entry))
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Worker(Option<Child>);

impl Worker {
    fn start(path: &Path, recover: bool, crash: bool) -> Self {
        let mut command = Command::new(std::env::current_exe().expect("this test executable"));
        command
            .args([
                "--exact",
                "renderer_checkpoint_worker",
                "--ignored",
                "--nocapture",
            ])
            .env("ATOMIC_TEST_RENDERER_RECOVERY_DIR", path)
            .env(
                "ATOMIC_TEST_RENDERER_RECOVER",
                if recover { "1" } else { "0" },
            )
            .env_remove("ATOMIC_FAILPOINT")
            .env_remove("ATOMIC_FAILPOINT_LOG")
            .env_remove("ATOMIC_FAILPOINT_PANIC")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if crash {
            command.env("ATOMIC_FAILPOINT", CHECKPOINT);
        }
        Self(Some(command.spawn().expect("start Durare worker")))
    }

    async fn output(mut self) -> Output {
        tokio::task::spawn_blocking(move || {
            self.0
                .take()
                .expect("worker child")
                .wait_with_output()
                .expect("reap Durare worker")
        })
        .await
        .expect("wait for Durare worker")
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn admissions(steps: &[StepRecord]) -> impl Iterator<Item = Admission> + '_ {
    steps.iter().filter_map(|step| {
        if step.name != ADMIT {
            return None;
        }
        assert_eq!(step.error, None);
        step.output
            .as_ref()
            .map(|output| serde_json::from_value(output.clone()).expect("recorded admission"))
    })
}

async fn wait_for<T>(mut inspect: impl AsyncFnMut() -> Option<T>) -> T {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(result) = inspect().await {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("the worker did not answer before the deadline")
}

async fn send(runtime: &Durare, request: Request) -> Admission {
    let receipt = request.receipt.clone();
    runtime
        .send(RUN, TOPIC, request, &receipt)
        .await
        .expect("send durable append");
    wait_for(async || {
        let steps = runtime.steps(RUN).await.expect("read checkpoint");
        admissions(&steps).find(|reply| reply.receipt == receipt)
    })
    .await
}

fn checkpoint_append(journal: &[Value], lease: &Lease, entries: Vec<Value>) -> Vec<Recorded> {
    let mut recorded: Vec<Recorded> = Vec::new();
    for mut entry in entries {
        assert!(matches!(
            entry["kind"].as_str(),
            Some("read" | "settle" | "delivery")
        ));
        let same_entry = |prior: &&Value| {
            prior["kind"] == entry["kind"]
                && if entry["kind"] == "delivery" {
                    prior["answers"] == entry["answers"]
                } else {
                    prior["key"] == entry["key"]
                }
        };
        let prior = journal
            .iter()
            .chain(recorded.iter().map(|record| &record.entry))
            .find(same_entry);
        if let Some(prior) = prior {
            recorded.push(Recorded {
                entry: prior.clone(),
                existing: true,
            });
        } else {
            let added = recorded.iter().filter(|record| !record.existing).count();
            entry["seq"] = json!(journal.len() + added + 1);
            entry["journal"] = json!(RUN);
            entry["epoch"] = json!(lease.epoch);
            recorded.push(Recorded {
                entry,
                existing: false,
            });
        }
    }
    recorded
}

async fn journal(ctx: impl WorkflowContext) -> Result<Vec<Value>, DurableError> {
    let mut journal = Vec::new();
    loop {
        let request = ctx
            .recv::<Request>(TOPIC, WAIT)
            .await?
            .ok_or_else(|| DurableError::Failed("timed out waiting for renderer append".into()))?;
        let history = journal.clone();
        let reply = ctx
            .transaction(ADMIT, move |mut tx| {
                let Request {
                    receipt,
                    lease,
                    entries,
                } = request.clone();
                let history = history.clone();
                Box::pin(async move {
                    // Validation and the journal append's durable checkpoint commit together.
                    let entries = match transactional_claim::validate(&mut tx, &lease).await {
                        Ok(()) => Some(checkpoint_append(&history, &lease, entries)),
                        Err(DurableError::Parked { .. }) => None,
                        Err(error) => return Err(error),
                    };
                    Ok(Admission { receipt, entries })
                })
            })
            .await?;
        // Both the input and its reply replay at their original Durare positions.
        // A new key that sorts before an older key is appended at the end.
        journal.extend(reply.into_entries());
        if journal.iter().any(|entry| {
            entry["kind"] == "settle" && entry["key"] == json!([{"name": RUN}, {"name": "$settle"}])
        }) {
            return Ok(journal);
        }
    }
}

async fn render(
    runtime: Arc<Durare>,
    lease: Lease,
    recover: bool,
    mut crashed: Option<Worker>,
) -> process::Run {
    let graph: Value = serde_json::from_str(include_str!("fixtures/renderer/renderer-graph.json"))
        .expect("captured renderer graph");
    let mut modules = graph["modules"]
        .as_object()
        .expect("captured modules")
        .clone();
    modules.insert(
        ENTRY.to_owned(),
        include_str!("fixtures/renderer/durare_recovery.mjs").into(),
    );
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let env = json!({
            "NODE_ENV": "production",
            "EPOCH": lease.epoch.to_string(),
            "RECOVER": recover.to_string(),
        });
        process::run_graph(ENTRY, modules, env, move |call| handle.block_on(async {
            let params = &call["params"];
            match call["method"].as_str() {
                Some("hello") => Ok(json!({ "protocol": 1, "host": "durare-test" })),
                Some("fold") => {
                    assert_eq!(params["journal"], RUN);
                    let steps = runtime.steps(RUN).await.expect("recover durable journal");
                    let entries: Vec<_> = admissions(&steps).flat_map(Admission::into_entries).collect();
                    let after = params["after"].as_u64().unwrap_or(0);
                    Ok(json!({
                        "journal": RUN,
                        "epoch": lease.epoch,
                        "head": entries.len(),
                        "entries": entries.into_iter().filter(|entry| entry["seq"].as_u64().expect("journal sequence") > after).collect::<Vec<_>>(),
                    }))
                }
                Some("append") => {
                    assert_eq!(params["journal"], RUN);
                    assert_eq!(params["epoch"], lease.epoch);
                    let receipt = format!("{}:{}", lease.epoch, call["id"]);
                    let request = Request {
                        receipt,
                        lease: lease.clone(),
                        entries: params["entries"].as_array().expect("renderer entries").clone(),
                    };
                    if let Some(worker) = crashed.take() {
                        let receipt = request.receipt.clone();
                        runtime
                            .send(RUN, TOPIC, request, &receipt)
                            .await
                            .expect("send read to the worker that will die");
                        let output = worker.output().await;
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        assert_eq!(output.status.signal(), Some(libc::SIGKILL), "{stderr}");
                        assert!(
                            stderr.lines().any(|line| line == format!("failpoint {CHECKPOINT}: killing the process")),
                            "{stderr}"
                        );
                        return Err(("unavailable", "Durare worker died before acknowledgement"));
                    }
                    let reply = send(&runtime, request).await;
                    match reply.entries {
                        Some(entries) => Ok(json!({ "entries": entries })),
                        None => Err(("stale-epoch", "bead lease has been replaced")),
                    }
                }
                _ => Err(("invalid", "recovery test host does not serve this method")),
            }
        }))
    })
    .await
    .expect("join native renderer")
}

async fn claim(graph: &SqliteStore, claimant: &str) -> Lease {
    graph
        .claim(
            Actor::agent(claimant),
            claimant.into(),
            RUN.into(),
            LEASE_TTL,
        )
        .await
        .expect("claim journal bead")
        .expect("journal bead is available")
}

async fn setup() -> (Scratch, SqliteStore, Arc<AtomicU64>, Arc<Durare>) {
    let path = std::env::temp_dir().join(format!(
        "atomic-renderer-recovery-{:016x}",
        getrandom::u64().expect("scratch directory nonce")
    ));
    fs::create_dir(&path).expect("create isolated recovery directory");
    let scratch = Scratch(path);
    let db = scratch.0.join("bead.sqlite");
    let start = SystemTime::now();
    let elapsed = Arc::new(AtomicU64::new(0));
    let clock = elapsed.clone();
    let graph = SqliteStore::open(&db, move || {
        start + Duration::from_secs(clock.load(Ordering::Relaxed))
    })
    .expect("open the same database for graph claims and Durare");
    graph
        .create_item(
            Actor::agent("fixture"),
            "create".into(),
            Draft::new(RUN, "Renderer recovery"),
        )
        .await
        .expect("create the journal bead");
    let runtime = Durare::sqlite(&db).await.expect("inspect the workflow");
    (scratch, graph, elapsed, Arc::new(runtime))
}

async fn running(runtime: &Durare) {
    wait_for(async || {
        (runtime.status(RUN).await.expect("worker status") == Some(RunStatus::Pending))
            .then_some(())
    })
    .await;
}

fn report(run: process::Run) -> Value {
    assert!(
        run.status.success(),
        "{} {:?}\n{}",
        run.status,
        run.calls,
        run.stderr
    );
    run.report
        .unwrap_or_else(|| panic!("no renderer report: {:?}\n{}", run.calls, run.stderr))
}

fn assert_worker_finished(output: Output) {
    assert!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn renderer_recovers_the_original_read_after_durare_worker_death() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let old_lease = claim(&graph, "before-crash").await;
    let first = Worker::start(&scratch.0, false, true);
    running(&runtime).await;
    let interrupted = report(render(runtime.clone(), old_lease.clone(), false, Some(first)).await);
    assert_eq!(interrupted["settled"], Value::Null, "{interrupted}");
    assert_eq!(interrupted["evaluations"], json!(["z"]), "{interrupted}");
    assert_eq!(interrupted["callbacks"], json!([]), "{interrupted}");
    assert_eq!(
        interrupted["errors"],
        json!(["HostError: Durare worker died before acknowledgement"]),
        "{interrupted}"
    );
    assert_eq!(
        runtime.status(RUN).await.expect("crashed status"),
        Some(RunStatus::Pending)
    );

    let checkpoint = runtime.steps(RUN).await.expect("steps after SIGKILL");
    let persisted: Vec<_> = admissions(&checkpoint)
        .flat_map(Admission::into_entries)
        .collect();
    assert_eq!(
        persisted,
        vec![json!({
            "journal": RUN, "seq": 1, "epoch": old_lease.epoch, "kind": "read",
            "key": [{"name": RUN}, {"name": "z"}, {"name": "value"}], "payload": {"value": 11},
        })]
    );

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let new_lease = claim(&graph, "after-crash").await;
    assert!(new_lease.epoch > old_lease.epoch);
    let second = Worker::start(&scratch.0, true, false);
    let mut old_read = persisted[0].clone();
    let read = old_read.as_object_mut().expect("journal read");
    read.remove("seq");
    read.remove("epoch");
    read.remove("journal");
    old_read["payload"]["value"] = json!(99);
    let refused = send(
        &runtime,
        Request {
            receipt: "old-epoch-retry".into(),
            lease: old_lease,
            entries: vec![old_read],
        },
    )
    .await;
    assert!(
        refused.entries.is_none(),
        "an old epoch cannot write or receive a duplicate result"
    );

    let recovered = report(render(runtime.clone(), new_lease, true, None).await);
    assert_worker_finished(second.output().await);
    assert_eq!(recovered["evaluations"], json!(["a"]), "{recovered}");
    assert_eq!(recovered["errors"], json!([]), "{recovered}");
    assert_eq!(recovered["storeErrors"], json!([]), "{recovered}");
    assert_eq!(recovered["issues"], json!([]), "{recovered}");
    assert_eq!(
        recovered["settled"],
        json!({"status": "done", "output": {"a": 29, "z": 11}}),
        "{recovered}"
    );
    let steps = runtime.steps(RUN).await.expect("recovered checkpoints");
    assert_eq!(&steps[..checkpoint.len()], checkpoint.as_slice());
    let reads: Vec<_> = admissions(&steps)
        .flat_map(Admission::into_entries)
        .filter(|entry| entry["kind"] == "read")
        .collect();
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0], persisted[0]);
    assert_eq!(reads[1]["key"][1]["name"], "a");
    assert_eq!(reads[1]["payload"]["value"], 29);
    assert_eq!(
        runtime.status(RUN).await.expect("recovered status"),
        Some(RunStatus::Succeeded)
    );

    let (scratch, graph, _, baseline) = setup().await;
    let baseline_lease = claim(&graph, "uninterrupted").await;
    let worker = Worker::start(&scratch.0, false, false);
    running(&baseline).await;
    let uninterrupted = report(render(baseline, baseline_lease, false, None).await);
    assert_worker_finished(worker.output().await);
    assert_eq!(
        uninterrupted["evaluations"],
        json!(["z", "a"]),
        "{uninterrupted}"
    );
    assert_eq!(recovered["settled"], uninterrupted["settled"]);
}

#[tokio::test]
#[ignore = "subprocess for renderer_recovers_the_original_read_after_durare_worker_death"]
async fn renderer_checkpoint_worker() {
    let path = PathBuf::from(
        std::env::var_os("ATOMIC_TEST_RENDERER_RECOVERY_DIR").expect("recovery directory"),
    );
    let recover = std::env::var("ATOMIC_TEST_RENDERER_RECOVER").expect("worker role") == "1";
    tokio::time::timeout(Duration::from_secs(60), async move {
        let mut runtime = Durare::sqlite(&path.join("bead.sqlite"))
            .await
            .expect("open runtime");
        runtime.register(RUN, |ctx, (): ()| journal(ctx));
        runtime.launch().await.expect("launch runtime");
        if recover {
            assert_eq!(runtime.recover().await.expect("recover bead"), 1);
        } else {
            runtime.start(RUN, RUN, ()).await.expect("start bead");
        }
        runtime
            .result::<Vec<Value>>(RUN)
            .await
            .expect("bead output");
        runtime
            .shutdown(Duration::from_secs(3))
            .await
            .expect("shut down runtime");
    })
    .await
    .expect("recovery worker timed out");
}
