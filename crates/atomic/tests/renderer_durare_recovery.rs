// SPDX-License-Identifier: Apache-2.0
//! Drive two fresh native React renderers through the same Durare journal.
//! The first Durare worker dies after committing a read and before host acknowledgement.
//! A separate scenario keeps a durable signal receive open while a sibling commits.
//! A checkpointed Codex anchor also survives a worker loss and a graph reclaim.

#![cfg(unix)]

#[path = "fixtures/renderer/process.rs"]
mod process;

use atomic_core::{
    git::{Git, Signature},
    worktree::{StepCommit, Worktree, Worktrees},
};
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
const RECOVERY_ENTRY: &str = "atomic-renderer:///durare-recovery.mjs";
const SIGNAL_ENTRY: &str = "atomic-renderer:///durare-signal.mjs";
const CODEX_ENTRY: &str = "atomic-renderer:///durare-codex.mjs";
const CODEX_WORKTREE: &str = "pinned-worktree";
const SIGNAL_RUN: &str = "renderer-release-wait";
const SUBSCRIBE: &str = "renderer-subscribe";
const SUBSCRIBED: &str = "renderer-subscribed";
const RELEASE: &str = "renderer-release";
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

#[derive(Serialize, Deserialize)]
struct SignalDelivery {
    key: Value,
    message: Value,
}

enum Scenario {
    Baseline,
    Recover,
    Signal,
    Codex(Worktrees, PathBuf),
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Worker(Option<Child>);

impl Worker {
    fn start(path: &Path, scenario: Scenario, crash: bool) -> Self {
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
                if matches!(scenario, Scenario::Recover) {
                    "1"
                } else {
                    "0"
                },
            )
            .env(
                "ATOMIC_TEST_RENDERER_SIGNAL",
                if matches!(scenario, Scenario::Signal) {
                    "1"
                } else {
                    "0"
                },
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

async fn wait_for_signal(ctx: impl WorkflowContext) -> Result<SignalDelivery, DurableError> {
    let key = ctx
        .recv::<Value>(SUBSCRIBE, WAIT)
        .await?
        .ok_or_else(|| DurableError::Failed("no signal subscription".into()))?;
    let key = ctx.step(SUBSCRIBED, |_| async move { Ok(key) }).await?;
    let message = ctx
        .recv::<Value>(RELEASE, WAIT)
        .await?
        .ok_or_else(|| DurableError::Failed("no release signal".into()))?;
    Ok(SignalDelivery { key, message })
}

async fn journal(ctx: impl WorkflowContext, signal: bool) -> Result<Vec<Value>, DurableError> {
    if signal {
        ctx.start_child_as::<(), SignalDelivery>(SIGNAL_RUN, SIGNAL_RUN, ())
            .await?;
    }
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
    scenario: Scenario,
    mut crashed: Option<Worker>,
) -> process::Run {
    let graph: Value = serde_json::from_str(include_str!("fixtures/renderer/renderer-graph.json"))
        .expect("captured renderer graph");
    let mut modules = graph["modules"]
        .as_object()
        .expect("captured modules")
        .clone();
    let signal = matches!(scenario, Scenario::Signal);
    let recover = matches!(scenario, Scenario::Recover);
    let (entry, source, codex) = match scenario {
        Scenario::Signal => (
            SIGNAL_ENTRY,
            include_str!("fixtures/renderer/durare_signal.mjs"),
            None,
        ),
        Scenario::Codex(worktrees, old_checkout) => (
            CODEX_ENTRY,
            include_str!("fixtures/renderer/durare_codex.mjs"),
            Some((worktrees, old_checkout)),
        ),
        _ => (
            RECOVERY_ENTRY,
            include_str!("fixtures/renderer/durare_recovery.mjs"),
            None,
        ),
    };
    modules.insert(entry.to_owned(), source.into());
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let env = json!({
            "NODE_ENV": "production",
            "EPOCH": lease.epoch.to_string(),
            "RECOVER": recover.to_string(),
        });
        let mut signal_published = false;
        process::run_graph(entry, modules, env, move |call| handle.block_on(async {
            let params = &call["params"];
            match call["method"].as_str() {
                Some("hello") => Ok(json!({ "protocol": 1, "host": "durare-test" })),
                Some("fold") => {
                    assert_eq!(params["journal"], RUN);
                    if signal && !signal_published {
                        signal_published = publish_signal(&runtime, &lease).await;
                    }
                    if let Some(wait) = params["waitMs"].as_u64() {
                        // The test transport handles one host call at a time.
                        tokio::time::sleep(Duration::from_millis(wait.min(20))).await;
                    }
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
                Some("readSignals") if signal => {
                    assert_eq!(params["journal"], RUN);
                    assert_eq!(params["epoch"], lease.epoch);
                    assert_eq!(params["channel"], RELEASE);
                    wait_for(async || {
                        runtime.status(SIGNAL_RUN).await.expect("signal workflow started")
                    }).await;
                    runtime.send(SIGNAL_RUN, SUBSCRIBE, &params["key"], "subscribe").await
                        .expect("record the renderer's signal subscription");
                    wait_for(async || {
                        let steps = runtime.steps(SIGNAL_RUN).await.expect("signal wait checkpoints");
                        steps.iter().any(|step| step.name == SUBSCRIBED && step.output.is_some()).then_some(())
                    }).await;
                    Ok(json!({"recorded": null}))
                }
                Some("turn") if codex.is_some() => {
                    let (worktrees, old_checkout) = codex.as_ref().expect("Codex fixture");
                    finish_scripted_turn(&runtime, &lease, params, worktrees, old_checkout).await
                }
                Some("append") => {
                    assert_eq!(params["journal"], RUN);
                    assert_eq!(params["epoch"], lease.epoch);
                    let receipt = format!("{}:{}", lease.epoch, call["id"]);
                    let entries = params["entries"].as_array().expect("renderer entries");
                    assert!(entries.iter().all(|entry| matches!(
                        entry["kind"].as_str(),
                        Some("read" | "settle" | "delivery")
                    )));
                    let request = Request {
                        receipt,
                        lease: lease.clone(),
                        entries: entries.clone(),
                    };
                    if let Some(worker) = crashed.take() {
                        let receipt = request.receipt.clone();
                        runtime
                            .send(RUN, TOPIC, request, &receipt)
                            .await
                            .expect("send read to the worker that will die");
                        assert_checkpoint_crash(worker.output().await);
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

async fn publish_signal(runtime: &Durare, lease: &Lease) -> bool {
    if runtime.status(SIGNAL_RUN).await.expect("signal status") != Some(RunStatus::Succeeded) {
        return false;
    }
    // The host projects the durable receive into the same ordered journal as
    // renderer writes. Fold exposes it only after the graph-fenced append.
    let SignalDelivery { key, message } = runtime
        .result(SIGNAL_RUN)
        .await
        .expect("durable signal receive");
    let reply = send(
        runtime,
        Request {
            receipt: "received-release".into(),
            lease: lease.clone(),
            entries: vec![json!({
                "key": key,
                "kind": "signal",
                "payload": {"channel": RELEASE, "messages": [message], "cursor": 1},
            })],
        },
    )
    .await;
    assert!(
        reply.entries.is_some(),
        "the signal's bead lease is still current"
    );
    true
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

fn assert_checkpoint_crash(output: Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(libc::SIGKILL), "{stderr}");
    let expected = format!("failpoint {CHECKPOINT}: killing the process");
    assert!(stderr.lines().any(|line| line == expected), "{stderr}");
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
    let first = Worker::start(&scratch.0, Scenario::Baseline, true);
    running(&runtime).await;
    let interrupted = report(
        render(
            runtime.clone(),
            old_lease.clone(),
            Scenario::Baseline,
            Some(first),
        )
        .await,
    );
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
    let second = Worker::start(&scratch.0, Scenario::Recover, false);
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

    let recovered = report(render(runtime.clone(), new_lease, Scenario::Recover, None).await);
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
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&baseline).await;
    let uninterrupted = report(render(baseline, baseline_lease, Scenario::Baseline, None).await);
    assert_worker_finished(worker.output().await);
    assert_eq!(
        uninterrupted["evaluations"],
        json!(["z", "a"]),
        "{uninterrupted}"
    );
    assert_eq!(recovered["settled"], uninterrupted["settled"]);
}

fn settle_for(name: &str, entry: &Value) -> bool {
    entry["kind"] == "settle"
        && entry["key"] == json!([{"name": RUN}, {"name": name}, {"name": "$settle"}])
}

#[tokio::test]
async fn renderer_sibling_settles_while_a_durare_signal_receive_waits() {
    let (scratch, graph, _, runtime) = setup().await;
    let lease = claim(&graph, "signal-fixture").await;
    let worker = Worker::start(&scratch.0, Scenario::Signal, false);
    running(&runtime).await;
    let renderer = tokio::spawn(render(runtime.clone(), lease, Scenario::Signal, None));

    // No release is sent until the other scope's settlement is durable.
    let fast = wait_for(async || {
        let steps = runtime.steps(RUN).await.expect("bead checkpoints");
        let mut journal = admissions(&steps).flat_map(Admission::into_entries);
        journal.find(|entry| settle_for("fast", entry))
    })
    .await;
    assert_eq!(fast["payload"]["output"], "fast done");
    let wait_steps = runtime.steps(SIGNAL_RUN).await.expect("pending receive");
    assert!(
        wait_steps
            .iter()
            .any(|step| step.name == SUBSCRIBED && step.output.is_some())
    );
    assert_eq!(
        runtime.status(SIGNAL_RUN).await.expect("signal status"),
        Some(RunStatus::Pending)
    );
    let steps = runtime.steps(RUN).await.expect("before release");
    assert!(
        !admissions(&steps)
            .flat_map(Admission::into_entries)
            .any(|entry| entry["kind"] == "signal" || settle_for("slow", &entry))
    );

    runtime
        .send(SIGNAL_RUN, RELEASE, "slow released", "test-release")
        .await
        .expect("send release");
    let observed = report(renderer.await.expect("join signal renderer"));
    assert_worker_finished(worker.output().await);
    assert_eq!(observed["errors"], json!([]), "{observed}");
    assert_eq!(observed["storeErrors"], json!([]), "{observed}");
    assert_eq!(
        observed["settled"],
        json!({"status": "done", "output": {"fast": "fast done", "slow": "slow released"}}),
        "{observed}"
    );
    let steps = runtime.steps(RUN).await.expect("after release");
    let journal: Vec<_> = admissions(&steps)
        .flat_map(Admission::into_entries)
        .collect();
    let signal = journal
        .iter()
        .find(|entry| entry["kind"] == "signal")
        .expect("signal entry");
    let slow = journal
        .iter()
        .find(|entry| settle_for("slow", entry))
        .expect("slow settlement");
    let sequence = |entry: &Value| entry["seq"].as_u64().expect("journal sequence");
    assert!(sequence(&fast) < sequence(signal) && sequence(signal) < sequence(slow));
    assert_eq!(signal["payload"]["messages"], json!(["slow released"]));
}

fn codex_key(name: &str, turn: &str) -> Value {
    json!([{"name": RUN}, {"name": "coder"}, {"name": name, "id": turn}])
}

fn checkout_for(epoch: i64) -> String {
    format!("{CODEX_WORKTREE}-epoch-{epoch}")
}

fn codex_worktree(scratch: &Path, epoch: i64) -> (Worktrees, PathBuf, StepCommit) {
    let git = Git::find().expect("git for the checkpoint fixture");
    let root = scratch.join("repo");
    fs::create_dir(&root).expect("create private test repository");
    // Bootstrap an empty parent commit. Atomic makes and restores the actual turn commit.
    for args in [
        &["init", "--quiet", "--template="][..],
        &[
            "-c",
            "user.name=Atomic",
            "-c",
            "user.email=atomic@localhost",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "--quiet",
            "-m",
            "Base",
        ],
    ] {
        let output = Command::new(git.program())
            .current_dir(&root)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("bootstrap the test repository");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let trees =
        Worktrees::open_at(&root, scratch.join("worktrees")).expect("open Atomic worktrees");
    let base = trees
        .pin_base(RUN, "HEAD")
        .expect("pin the run's starting commit");
    let tree = trees
        .prepare(RUN, &checkout_for(epoch), &base)
        .expect("prepare the first epoch's worktree");
    fs::write(tree.path.join("tracked.txt"), "completed edit\n").expect("completed turn edit");
    let checkpoint = trees
        .commit(&tree, "Finished turn", &Signature::default())
        .expect("checkpoint the completed turn");
    fs::write(tree.path.join("tracked.txt"), "unfinished edit\n").expect("partial edit");
    fs::write(tree.path.join("untracked.txt"), "unfinished\n").expect("partial file");
    (trees, tree.path, checkpoint)
}

type HostError = (&'static str, &'static str);

/// This is the precondition of the scripted test host. It reads the ordered Durare
/// projection; a renderer request cannot substitute a different anchor or policy.
async fn prepare_scripted_follow_up(
    runtime: &Durare,
    lease: &Lease,
    params: &Value,
    worktrees: &Worktrees,
) -> Result<Worktree, HostError> {
    if lease.item_id != RUN
        || params["journal"] != RUN
        || params["epoch"] != lease.epoch
        || params["key"] != codex_key("$turn", "2")
    {
        return Err(("invalid", "invalid scripted turn request"));
    }
    let token = lease.clone();
    match runtime
        .control_transaction(move |mut tx| {
            let token = token.clone();
            Box::pin(async move { transactional_claim::validate(&mut tx, &token).await })
        })
        .await
    {
        Ok(()) => {}
        Err(DurableError::Parked { .. }) => {
            return Err(("stale-epoch", "bead lease has been replaced"));
        }
        Err(error) => panic!("verify the scripted host's worktree authorization: {error}"),
    }
    let steps = runtime
        .steps(RUN)
        .await
        .expect("read committed turn and policy");
    let entries: Vec<_> = admissions(&steps)
        .flat_map(Admission::into_entries)
        .collect();
    let thread_key = json!([{"name": RUN}, {"name": "coder"}, {"name": "$thread"}]);
    let frozen = &entries
        .iter()
        .find(|entry| entry["kind"] == "read" && entry["key"] == thread_key)
        .expect("committed thread policy")["payload"]["value"];
    let prior_turn_key = codex_key("$turn", "1");
    let completed = &entries
        .iter()
        .find(|entry| entry["kind"] == "turn" && entry["key"] == prior_turn_key)
        .expect("committed first turn")["payload"];
    assert_eq!(completed["status"], "completed");
    let commit = completed["commit"].as_str().expect("committed worktree ID");
    let after = json!({
        "threadId": completed["threadId"], "turnId": completed["turnId"], "commit": commit,
    });
    if params["after"] != after || &params["agent"] != frozen {
        return Err((
            "invalid",
            "scripted turn does not match the committed anchor and policy",
        ));
    }

    // Checkout names come from the graph lease that passed validation. Under
    // takeover the old writer's checkout remains separate, even if it keeps writing.
    let restored = worktrees
        .prepare(RUN, &checkout_for(lease.epoch), commit)
        .expect("restore worktree in the current epoch");
    assert_eq!(restored.base, commit);
    Ok(restored)
}

async fn finish_scripted_turn(
    runtime: &Durare,
    lease: &Lease,
    params: &Value,
    worktrees: &Worktrees,
    old_checkout: &Path,
) -> Result<Value, HostError> {
    let restored = prepare_scripted_follow_up(runtime, lease, params, worktrees).await?;
    assert_ne!(restored.path.as_path(), old_checkout);
    assert_eq!(
        fs::read_to_string(old_checkout.join("tracked.txt"))
            .expect("old checkout still has the partial edit"),
        "unfinished edit\n"
    );
    assert_eq!(
        fs::read_to_string(old_checkout.join("untracked.txt"))
            .expect("old checkout still has the partial file"),
        "unfinished\n"
    );
    // Simulate a stale writer still holding its own directory after the new checkout exists.
    fs::write(old_checkout.join("tracked.txt"), "late edit\n").expect("late tracked edit");
    fs::write(old_checkout.join("untracked.txt"), "late file\n").expect("late untracked write");
    assert_eq!(
        fs::read_to_string(restored.path.join("tracked.txt")).expect("restored edit"),
        "completed edit\n"
    );
    assert!(
        !restored
            .path
            .join("untracked.txt")
            .try_exists()
            .expect("new checkout excludes the partial file")
    );
    let commit = &restored.base;
    // The fixture scripts the model outcome. It does not implement the production Codex fork.
    let reply = send(
        runtime,
        Request {
            receipt: "scripted-follow-up".into(),
            lease: lease.clone(),
            entries: vec![json!({
                "kind": "turn",
                "key": params["key"],
                "payload": {
                    "status": "completed", "threadId": "scripted-fork", "turnId": "follow-up",
                    "baseCommit": commit, "commit": commit, "output": "follow-up done",
                    "usage": {"inputTokens": 11, "outputTokens": 7},
                },
            })],
        },
    )
    .await;
    if reply.entries.is_none() {
        return Err(("stale-epoch", "bead lease has been replaced"));
    }
    Ok(json!({"status": "started"}))
}

#[tokio::test]
async fn renderer_reuses_the_checkpointed_codex_anchor_through_graph_reclaim() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let lease = claim(&graph, "codex-holder").await;
    let (trees, old_checkout, worktree) = codex_worktree(&scratch.0, lease.epoch);
    assert_ne!(worktree.base, worktree.commit);
    let first = Worker::start(&scratch.0, Scenario::Baseline, true);
    running(&runtime).await;
    let spec = json!({
        "model": "pinned-model", "worktree": CODEX_WORKTREE, "sandbox": "read-only",
        "instructions": "Pinned initial policy.", "allowHosts": [],
    });
    let anchor = json!({"threadId": "original-thread", "turnId": "original-turn", "commit": worktree.commit});
    let thread = json!({
        "kind": "read",
        "key": [{"name": RUN}, {"name": "coder"}, {"name": "$thread"}],
        "payload": {"value": spec},
    });
    let input = json!({
        "kind": "read",
        "key": codex_key("$input", "1"),
        "payload": {"value": {"input": "Original task.", "turn": "Original task.", "reserveTokens": 256}},
    });
    let turn = json!({
        "kind": "turn",
        "key": codex_key("$turn", "1"),
        "payload": {
            "status": "completed", "threadId": anchor["threadId"], "turnId": anchor["turnId"],
            "baseCommit": worktree.base, "commit": worktree.commit, "output": "first turn done",
            "usage": {"inputTokens": 11, "outputTokens": 7},
        },
    });
    let receipt = "checkpoint-completed-turn";
    runtime
        .send(
            RUN,
            TOPIC,
            Request {
                receipt: receipt.into(),
                lease: lease.clone(),
                entries: vec![thread.clone(), input, turn.clone()],
            },
            receipt,
        )
        .await
        .expect("submit completed turn to the worker");
    assert_checkpoint_crash(first.output().await);
    let checkpoint = runtime.steps(RUN).await.expect("checkpoint at crash");
    assert_eq!(
        admissions(&checkpoint)
            .flat_map(Admission::into_entries)
            .count(),
        3
    );

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let new_lease = claim(&graph, "codex-recovery").await;
    assert!(new_lease.epoch > lease.epoch);
    let epoch = new_lease.epoch;
    let old_epoch = lease.epoch;
    let second = Worker::start(&scratch.0, Scenario::Recover, false);
    let mut replacement = thread;
    replacement["payload"]["value"]["sandbox"] = json!("workspace-write");
    let mut replaced_turn = turn;
    replaced_turn["payload"]["threadId"] = json!("forged-thread");
    replaced_turn["payload"]["turnId"] = json!("forged-turn");
    replaced_turn["payload"]["commit"] = json!(worktree.base);
    let mut forged_turn = replaced_turn.clone();
    forged_turn["key"] = codex_key("$turn", "2");
    let refused = send(
        &runtime,
        Request {
            receipt: "stale-anchor-write".into(),
            lease: lease.clone(),
            entries: vec![replacement, replaced_turn, forged_turn],
        },
    )
    .await;
    assert!(
        refused.entries.is_none(),
        "the stale holder cannot alter the policy or forge a later turn"
    );

    let expected = json!({
        "journal": RUN,
        "epoch": epoch,
        "key": codex_key("$turn", "2"),
        "agent": spec,
        "after": anchor,
        "input": "Turn\nFinish after recovery.",
        "reserveTokens": 238,
    });
    // Under the current lease, each forged value is refused before it can
    // create or replace a worktree. Use the same admission function as Host.turn.
    let next_checkout = trees.path(RUN, &checkout_for(epoch));
    let mut stale_turn = expected.clone();
    stale_turn["epoch"] = json!(old_epoch);
    let error = prepare_scripted_follow_up(&runtime, &lease, &stale_turn, &trees)
        .await
        .expect_err("reject the old lease before preparing a worktree");
    assert_eq!(error.0, "stale-epoch");
    for (object, field, value) in [
        ("after", "threadId", json!("other-thread")),
        ("after", "turnId", json!("other-turn")),
        ("after", "commit", json!(worktree.base)),
        ("agent", "model", json!("other-model")),
        ("agent", "worktree", json!("other-worktree")),
        ("agent", "sandbox", json!("workspace-write")),
        ("agent", "instructions", json!("Different instructions.")),
        ("agent", "allowHosts", json!(["other.invalid"])),
    ] {
        let mut forged = expected.clone();
        forged[object][field] = value;
        let error = prepare_scripted_follow_up(&runtime, &new_lease, &forged, &trees)
            .await
            .expect_err("reject forged anchor or policy under the current lease");
        assert_eq!(
            error,
            (
                "invalid",
                "scripted turn does not match the committed anchor and policy"
            ),
            "{object}.{field}"
        );
        assert!(
            !next_checkout
                .try_exists()
                .expect("no checkout from a refused request")
        );
    }
    let run = render(
        runtime.clone(),
        new_lease,
        Scenario::Codex(trees, old_checkout),
        None,
    )
    .await;
    let turns: Vec<_> = run
        .calls
        .iter()
        .filter(|call| call["method"] == "turn")
        .collect();
    assert_eq!(turns.len(), 1, "{:?}", run.calls);
    assert_eq!(turns[0]["params"], expected);
    let seen = report(run);
    assert_worker_finished(second.output().await);
    assert_eq!(seen["errors"], json!([]), "{seen}");
    assert_eq!(seen["storeErrors"], json!([]), "{seen}");
    assert_eq!(
        seen["settled"],
        json!({
            "status": "done",
            "output": {"status": "done", "output": "follow-up done", "commit": anchor["commit"]},
            "commit": anchor["commit"],
        }),
        "{seen}"
    );
    let recovered = runtime.steps(RUN).await.expect("recovered journal");
    assert_eq!(&recovered[..checkpoint.len()], checkpoint.as_slice());
    let turn_epochs: Vec<_> = admissions(&recovered)
        .flat_map(Admission::into_entries)
        .filter(|entry| entry["kind"] == "turn")
        .map(|entry| entry["epoch"].as_i64().expect("turn epoch"))
        .collect();
    assert_eq!(turn_epochs, [old_epoch, epoch]);
}

#[tokio::test]
#[ignore = "subprocess for the native renderer durability tests"]
async fn renderer_checkpoint_worker() {
    let path = PathBuf::from(
        std::env::var_os("ATOMIC_TEST_RENDERER_RECOVERY_DIR").expect("recovery directory"),
    );
    let recover = std::env::var("ATOMIC_TEST_RENDERER_RECOVER").expect("worker role") == "1";
    let signal = std::env::var("ATOMIC_TEST_RENDERER_SIGNAL").expect("worker scenario") == "1";
    tokio::time::timeout(Duration::from_secs(60), async move {
        let mut runtime = Durare::sqlite(&path.join("bead.sqlite"))
            .await
            .expect("open runtime");
        runtime.register(RUN, journal);
        runtime.register(SIGNAL_RUN, |ctx, (): ()| wait_for_signal(ctx));
        runtime.launch().await.expect("launch runtime");
        if recover {
            assert_eq!(runtime.recover().await.expect("recover bead"), 1);
        } else {
            runtime.start(RUN, RUN, signal).await.expect("start bead");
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
