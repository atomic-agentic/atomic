// SPDX-License-Identifier: Apache-2.0
//! Drive fresh native React renderers through the same Durare journal.
//! The first Durare worker dies after committing a read, settlement, or delivery and before host acknowledgement.
//! Other scenarios keep a durable signal receive, timer, or confined check pending while a sibling commits.
//! A checkpointed Codex anchor also survives a worker loss and a graph reclaim.

#![cfg(unix)]

#[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
#[path = "fixtures/renderer/long_check.rs"]
mod long_check;
#[path = "fixtures/renderer/process.rs"]
mod process;
#[path = "fixtures/renderer/random_worker.rs"]
mod random_worker;
#[path = "fixtures/renderer/scope_retirement_recovery.rs"]
mod scope_retirement_recovery;
#[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
mod support;

use atomic_core::{
    git::{Git, Signature},
    renderer_child::CHANNEL_MESSAGE_LIMIT,
    worktree::{StepCommit, Worktree, Worktrees},
};
use atomic_durable::{
    DEFAULT_VERSION, Database, DurableError, DurableRuntime, Durare, RunStatus, StepRecord,
    WorkflowContext,
    renderer_journal::{
        FoldPage, Projection, SNAPSHOT_FORMAT, SNAPSHOT_OPERATION, entry_fits_fold,
    },
    usage::{
        Admission as UsageAdmission, Caps, Charge, GuardedAdmission, Request as UsageRequest,
        Scope, Settlement,
    },
};
use atomic_graph::{
    renderer_admission::{
        DispatchState, ObservedTurn, TurnAuthority, TurnDecline, advance_journal_head,
    },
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
use std::time::{Duration, Instant, SystemTime};

const RUN: &str = "renderer-recovery";
const TOPIC: &str = "renderer-append-input";
const ADMIT: &str = atomic_durable::renderer_journal::APPEND_OPERATION;
const CHECKPOINT: &str = "checkpoint:after:renderer-append";
const RECOVERY_ENTRY: &str = "atomic-renderer:///durare-recovery.mjs";
const SIGNAL_ENTRY: &str = "atomic-renderer:///durare-signal.mjs";
const CODEX_ENTRY: &str = "atomic-renderer:///durare-codex.mjs";
const CODEX_WORKTREE: &str = "pinned-worktree";
const SIGNAL_RUN: &str = "renderer-release-wait";
const OFFLINE_SIGNALS: usize = 2;
const SUBSCRIBE: &str = "renderer-subscribe";
const SUBSCRIBED: &str = "renderer-subscribed";
const RELEASE: &str = "renderer-release";
const TIMER_RUN: &str = "renderer-timer-wait";
const INDEPENDENT_RUN: &str = "renderer-independent-bead";
const JOURNAL_RUN_ENV: &str = "ATOMIC_TEST_RENDERER_JOURNAL_RUN";
const LIVENESS_PROJECT: &str = "renderer-liveness/test";
const ARM_TIMER: &str = "renderer-arm-timer";
const TEN_MINUTES_MS: i64 = 600_000;
const TIMER_SIBLING_LIMIT_MS: i64 = 10_000;
const WAIT: Duration = Duration::from_secs(30);
const LEASE_TTL: Duration = Duration::from_secs(30);
const LOAD_TURNS: usize = 1_000;
const LOAD_BATCH_TURNS: usize = 50;
const LOAD_CHECKPOINT_TURN: usize = 900;
// The openRoot-to-commit budget declared by atomal/spike/test_09_load.ts.
const LOAD_RECOVERY_LIMIT_MS: u64 = 5_000;
const LOAD_WRITERS: usize = 4;
const RESULTS_PER_WRITER: usize = 250;
const LOAD_WRITER_LIMIT: Duration = Duration::from_secs(120);
const LOAD_START: &str = "load-start";
const LOAD_WRITER_ENV: &str = "ATOMIC_TEST_RENDERER_LOAD_WRITER";

#[derive(Serialize, Deserialize)]
struct LoadWriter {
    lease: Lease,
    replaced: Option<Lease>,
}

fn load_ready(directory: &Path, run: &str) -> PathBuf {
    directory.join(format!("{run}.ready"))
}

#[derive(Clone, Serialize, Deserialize)]
struct Request {
    receipt: String,
    lease: Lease,
    entries: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_up_to: Option<u64>,
}

impl Request {
    fn append(receipt: String, lease: Lease, entries: Vec<Value>) -> Self {
        Self {
            receipt,
            lease,
            entries,
            snapshot_up_to: None,
        }
    }

    fn snapshot(receipt: String, lease: Lease, up_to: u64) -> Self {
        Self {
            receipt,
            lease,
            entries: Vec::new(),
            snapshot_up_to: Some(up_to),
        }
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_up_to: Option<u64>,
    #[serde(default)]
    entry_too_large: bool,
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
    messages: Vec<Value>,
}

enum Scenario {
    Baseline,
    Recover,
    Replay,
    Callback(&'static str),
    ScopeRetry {
        explicit: bool,
        recovering: bool,
    },
    RecoverLoad,
    Signal,
    OfflineSignals,
    Timer,
    #[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
    LongCheck(Option<PathBuf>),
    Codex(Worktrees, PathBuf),
}

#[derive(Serialize, Deserialize)]
enum JournalWait {
    None,
    Signal(usize),
    Timer,
}

#[derive(Clone, Copy, Debug)]
enum RecoveryCut {
    Read,
    Settle,
    Delivery,
    ErrorDelivery,
    AdvanceDelivery,
    ResultDelivery,
    ScopeRetirement,
}

impl RecoveryCut {
    fn checkpoint(self) -> &'static str {
        match self {
            Self::Read => CHECKPOINT,
            Self::Settle => "checkpoint:after:renderer-z-settle",
            Self::Delivery => "checkpoint:after:renderer-z-delivery",
            Self::ErrorDelivery => "checkpoint:after:renderer-error-delivery",
            Self::AdvanceDelivery => "checkpoint:after:renderer-advance-delivery",
            Self::ResultDelivery => "checkpoint:after:renderer-result-delivery",
            Self::ScopeRetirement => "checkpoint:after:renderer-scope-retirement",
        }
    }

    fn matches(self, entry: &Value) -> bool {
        let (kind, scope, leaf) = match self {
            Self::Read => ("read", "z", "value"),
            Self::Settle => ("settle", "z", "$settle"),
            Self::Delivery => ("delivery", "z", "$settle"),
            Self::ErrorDelivery => ("delivery", "broken", "$error"),
            Self::ScopeRetirement => {
                return scope_retirement_recovery::is_retirement(entry);
            }
            Self::AdvanceDelivery => {
                return entry["kind"] == "delivery"
                    && entry["key"] == json!([{"name": RUN}, {"name": "$advance", "id": "next"}]);
            }
            Self::ResultDelivery => {
                return entry["kind"] == "delivery"
                    && entry["key"] == json!([{"name": RUN}, {"name": "ship"}]);
            }
        };
        entry["kind"] == kind
            && entry["key"] == json!([{"name": RUN}, {"name": scope}, {"name": leaf}])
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
    fn start(path: &Path, scenario: Scenario, crash: bool) -> Self {
        Self::with_failpoint(path, scenario, crash.then_some(CHECKPOINT))
    }

    fn with_failpoint(path: &Path, scenario: Scenario, failpoint: Option<&str>) -> Self {
        Self(Some(
            Self::command(path, scenario, failpoint)
                .spawn()
                .expect("start Durare worker"),
        ))
    }

    fn load_writer(path: &Path, writer: &LoadWriter) -> Self {
        let config = serde_json::to_string(writer).expect("serialize load worker lease");
        Self(Some(
            Self::command(path, Scenario::Baseline, None)
                .env(LOAD_WRITER_ENV, config)
                .spawn()
                .expect("start load checkpoint writer"),
        ))
    }

    fn liveness_bead(path: &Path, run: &str, scenario: Scenario) -> Self {
        Self(Some(
            Self::command(path, scenario, None)
                .env(JOURNAL_RUN_ENV, run)
                .spawn()
                .expect("start Durare liveness worker"),
        ))
    }

    fn command(path: &Path, scenario: Scenario, failpoint: Option<&str>) -> Command {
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
                "ATOMIC_TEST_RENDERER_WAIT",
                match scenario {
                    Scenario::Signal => "signal",
                    Scenario::OfflineSignals => "offline-signals",
                    Scenario::Timer => "timer",
                    _ => "none",
                },
            )
            .env_remove(LOAD_WRITER_ENV)
            .env_remove(JOURNAL_RUN_ENV)
            .env_remove("ATOMIC_FAILPOINT")
            .env_remove("ATOMIC_FAILPOINT_LOG")
            .env_remove("ATOMIC_FAILPOINT_PANIC")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(failpoint) = failpoint {
            command.env("ATOMIC_FAILPOINT", failpoint);
        }
        command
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

    async fn crash_output(mut self) -> Output {
        wait_for(async || {
            self.0
                .as_mut()
                .expect("worker child")
                .try_wait()
                .expect("inspect Durare worker at crash cut")
        })
        .await;
        self.output().await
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
        if step.name != ADMIT && step.name != SNAPSHOT_OPERATION {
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
    let run = request.lease.item_id.clone();
    runtime
        .send(&run, TOPIC, request, &receipt)
        .await
        .expect("send durable append");
    wait_for(async || {
        let steps = runtime.steps(&run).await.expect("read checkpoint");
        admissions(&steps).find(|reply| reply.receipt == receipt)
    })
    .await
}

fn journal_head(journal: &[Value]) -> u64 {
    journal
        .last()
        .map_or(0, |entry| entry["seq"].as_u64().expect("journal sequence"))
}

fn checkpoint_append(
    journal: &[Value],
    lease: &Lease,
    entries: Vec<Value>,
) -> Option<Vec<Recorded>> {
    let mut recorded: Vec<Recorded> = Vec::new();
    let mut head = journal_head(journal);
    for mut entry in entries {
        let same_entry = |prior: &&Value| {
            prior["kind"] == entry["kind"]
                && entry["kind"] != "command"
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
            head += 1;
            entry["seq"] = json!(head);
            entry["journal"] = json!(lease.item_id);
            entry["epoch"] = json!(lease.epoch);
            if !entry_fits_fold(&entry, CHANNEL_MESSAGE_LIMIT) {
                return None;
            }
            recorded.push(Recorded {
                entry,
                existing: false,
            });
        }
    }
    Some(recorded)
}

async fn wait_for_signal(
    ctx: impl WorkflowContext,
    count: usize,
) -> Result<SignalDelivery, DurableError> {
    let key = ctx
        .recv::<Value>(SUBSCRIBE, WAIT)
        .await?
        .ok_or_else(|| DurableError::Failed("no signal subscription".into()))?;
    let key = ctx.step(SUBSCRIBED, |_| async move { Ok(key) }).await?;
    let mut messages = Vec::with_capacity(count);
    for _ in 0..count {
        let message = ctx
            .recv::<Value>(RELEASE, WAIT)
            .await?
            .ok_or_else(|| DurableError::Failed("no release signal".into()))?;
        messages.push(message);
    }
    if count == OFFLINE_SIGNALS && ctx.recv::<Value>(RELEASE, Duration::ZERO).await?.is_some() {
        return Err(DurableError::Failed(
            "unexpected duplicate release signal".into(),
        ));
    }
    Ok(SignalDelivery { key, messages })
}

async fn wait_for_timer(ctx: impl WorkflowContext) -> Result<(), DurableError> {
    let duration_ms = ctx
        .recv::<u64>(ARM_TIMER, WAIT)
        .await?
        .ok_or_else(|| DurableError::Failed("no timer arm request".into()))?;
    ctx.sleep(Duration::from_millis(duration_ms)).await
}

async fn timer_checkpoint(runtime: &Durare) -> Option<StepRecord> {
    runtime
        .steps(TIMER_RUN)
        .await
        .expect("timer wait checkpoints")
        .into_iter()
        .find(|step| {
            step.name == "DBOS.sleep"
                && step
                    .started_at
                    .zip(step.completed_at)
                    .is_some_and(|(armed, wake)| wake - armed == TEN_MINUTES_MS)
        })
}

async fn journal(ctx: impl WorkflowContext, wait: JournalWait) -> Result<Vec<Value>, DurableError> {
    match wait {
        JournalWait::None => {}
        JournalWait::Signal(count) => {
            ctx.start_child_as::<usize, SignalDelivery>(SIGNAL_RUN, SIGNAL_RUN, count)
                .await?;
        }
        JournalWait::Timer => {
            ctx.start_child_as::<(), ()>(TIMER_RUN, TIMER_RUN, ())
                .await?;
        }
    }
    let mut journal = Vec::new();
    let done = json!([{"name": ctx.workflow_id()}, {"name": "$settle"}]);
    loop {
        let request = ctx
            .recv::<Request>(TOPIC, WAIT)
            .await?
            .ok_or_else(|| DurableError::Failed("timed out waiting for renderer append".into()))?;
        let history = journal.clone();
        let run = ctx.workflow_id().to_owned();
        let operation = if request.snapshot_up_to.is_some() {
            SNAPSHOT_OPERATION
        } else {
            ADMIT
        };
        let reply = ctx
            .transaction(operation, move |mut tx| {
                let Request {
                    receipt,
                    lease,
                    entries,
                    snapshot_up_to,
                } = request.clone();
                let history = history.clone();
                let run = run.clone();
                Box::pin(async move {
                    let mut reply = Admission {
                        receipt,
                        entries: None,
                        snapshot_up_to: None,
                        entry_too_large: false,
                    };
                    if lease.item_id != run {
                        return Ok(reply);
                    }
                    // The same full graph lease fences appends and snapshot watermarks.
                    match transactional_claim::validate(&mut tx, &lease).await {
                        Ok(()) => {
                            if let Some(up_to) = snapshot_up_to {
                                if up_to > journal_head(&history) {
                                    return Err(DurableError::Failed(
                                        "snapshot beyond journal head".into(),
                                    ));
                                }
                                reply.snapshot_up_to = Some(up_to);
                            } else {
                                reply.entries = checkpoint_append(&history, &lease, entries);
                                reply.entry_too_large = reply.entries.is_none();
                                if let Some(last) = reply
                                    .entries
                                    .iter()
                                    .flatten()
                                    .rfind(|record| !record.existing)
                                {
                                    let head =
                                        last.entry["seq"].as_u64().expect("recorded sequence");
                                    advance_journal_head(
                                        &mut tx,
                                        &lease,
                                        &run,
                                        journal_head(&history),
                                        head,
                                    )
                                    .await?;
                                }
                            }
                        }
                        Err(DurableError::Parked { .. }) => {}
                        Err(error) => return Err(error),
                    }
                    Ok(reply)
                })
            })
            .await?;
        // Keep the existing append transaction and projection. Only the crash
        // hook distinguishes these two commits, before the renderer gets a reply.
        for cut in [
            RecoveryCut::Settle,
            RecoveryCut::Delivery,
            RecoveryCut::ErrorDelivery,
            RecoveryCut::AdvanceDelivery,
            RecoveryCut::ResultDelivery,
            RecoveryCut::ScopeRetirement,
        ] {
            if reply
                .entries
                .iter()
                .flatten()
                .any(|record| !record.existing && cut.matches(&record.entry))
            {
                atomic_durable::failpoint(cut.checkpoint());
            }
        }
        // Both the input and its reply replay at their original Durare positions.
        // A new key that sorts before an older key is appended at the end.
        journal.extend(reply.into_entries());
        if journal
            .iter()
            .any(|entry| entry["kind"] == "settle" && entry["key"] == done)
        {
            return Ok(journal);
        }
    }
}

async fn durable_projection(runtime: &Durare) -> Projection {
    project_journal(runtime, RUN).await
}

async fn project_journal(runtime: &Durare, run: &str) -> Projection {
    let steps = runtime.steps(run).await.expect("recover durable journal");
    Projection::from_steps(run, &steps, ADMIT).expect("project committed renderer history")
}

async fn record_snapshot(
    runtime: &Durare,
    lease: &Lease,
    receipt: String,
    params: &Value,
) -> Result<Value, (&'static str, &'static str)> {
    assert_eq!(params["journal"], RUN);
    assert_eq!(params["epoch"], lease.epoch);
    if params["state"]["format"] != SNAPSHOT_FORMAT {
        return Err(("invalid", "Unsupported renderer snapshot format"));
    }
    let up_to = params["upTo"]
        .as_u64()
        .ok_or(("invalid", "Invalid renderer snapshot watermark"))?;
    if up_to > durable_projection(runtime).await.head() {
        return Err(("invalid", "Snapshot exceeds the journal head"));
    }
    // The worker authors the checkpoint after fencing the lease. It stores only
    // the watermark, so every fold reads the exact prefix of committed entries.
    let reply = send(runtime, Request::snapshot(receipt, lease.clone(), up_to)).await;
    if reply.snapshot_up_to == Some(up_to) {
        Ok(Value::Null)
    } else {
        Err(("stale-epoch", "bead lease has been replaced"))
    }
}

async fn render(
    runtime: Arc<Durare>,
    lease: Lease,
    scenario: Scenario,
    mut crashed: Option<(Worker, RecoveryCut)>,
) -> process::Run {
    let graph: Value = serde_json::from_str(include_str!("fixtures/renderer/renderer-graph.json"))
        .expect("captured renderer graph");
    let mut modules = graph["modules"]
        .as_object()
        .expect("captured modules")
        .clone();
    let offline_signals = matches!(scenario, Scenario::OfflineSignals);
    let signal = offline_signals || matches!(scenario, Scenario::Signal);
    let timer = matches!(scenario, Scenario::Timer);
    let recover = matches!(scenario, Scenario::Recover | Scenario::Replay);
    let callback = match &scenario {
        Scenario::Callback(name) => *name,
        _ => "",
    };
    let scope_retry = match &scenario {
        Scenario::ScopeRetry {
            explicit,
            recovering,
        } => Some((*explicit, *recovering)),
        _ => None,
    };
    let recover_load = matches!(scenario, Scenario::RecoverLoad);
    let fold_only = recover_load || matches!(scenario, Scenario::Replay);
    #[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
    let fold_only = fold_only || matches!(scenario, Scenario::LongCheck(None));
    #[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
    let check_path = match &scenario {
        Scenario::LongCheck(path) => path.clone(),
        _ => None,
    };
    let (entry, source, codex) = match scenario {
        #[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
        Scenario::LongCheck(_) => (
            long_check::ENTRY,
            include_str!("fixtures/renderer/long_check.mjs"),
            None,
        ),
        Scenario::Signal | Scenario::OfflineSignals | Scenario::Timer => (
            SIGNAL_ENTRY,
            include_str!("fixtures/renderer/durare_signal.mjs"),
            None,
        ),
        Scenario::ScopeRetry { .. } => (
            scope_retirement_recovery::ENTRY,
            include_str!("fixtures/renderer/scope_retirement_recovery.mjs"),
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
            "JOURNAL": lease.item_id,
            "RECOVER": recover.to_string(),
            "CALLBACK": callback,
            "SCOPE_RETRY_ATTEMPT": scope_retry.is_some_and(|(explicit, _)| explicit).to_string(),
            "SCOPE_RETRY_RECOVERING": scope_retry.is_some_and(|(_, recovering)| recovering).to_string(),
            "DURARE_TIMER": timer.to_string(),
            "DURARE_OFFLINE_SIGNALS": offline_signals.to_string(),
            "LOAD_TURNS": if recover_load { LOAD_TURNS } else { 0 }.to_string(),
            "LOAD_RECOVERY_LIMIT_MS": LOAD_RECOVERY_LIMIT_MS.to_string(),
        });
        let mut signal_published = false;
        let mut paused_first_turn = false;
        let mut paged_projection: Option<(u64, Projection)> = None;
        process::run_graph(entry, modules, env, move |call| {
            handle.block_on(async {
                let params = &call["params"];
                let method = call["method"].as_str();
                if fold_only && !matches!(method, Some("hello" | "fold")) {
                    return Err(("invalid", "renderer replay has fold-only authority"));
                }
                match method {
                    Some("hello") => Ok(json!({ "protocol": 1, "host": "durare-test" })),
                    Some("fold") => {
                        assert_eq!(params["journal"], lease.item_id);
                        if signal && !signal_published {
                            signal_published = publish_signal(&runtime, &lease).await;
                        }
                        if let Some(wait) = params["waitMs"].as_u64() {
                            // The test transport handles one host call at a time.
                            tokio::time::sleep(Duration::from_millis(wait.min(20))).await;
                        }
                        let after = params
                            .get("after")
                            .map(|after| {
                                after
                                    .as_u64()
                                    .ok_or(("invalid", "Invalid renderer fold cursor"))
                            })
                            .transpose()?;
                        let page = params
                            .get("page")
                            .map(|page| {
                                serde_json::from_value::<FoldPage>(page.clone())
                                    .map_err(|_| ("invalid", "Invalid renderer fold page"))
                            })
                            .transpose()?;
                        // A cursor pins the committed prefix for the whole page stream.
                        // Load it on the first request, then release it at the end of that stream
                        // so a later fold can see new Durare checkpoints.
                        let through = page.and_then(|cursor| cursor.through);
                        let projection = match paged_projection.take() {
                            Some((horizon, projection)) if through == Some(horizon) => projection,
                            _ => project_journal(&runtime, &lease.item_id).await,
                        };
                        let reply = projection.fold(lease.epoch, after, page, CHANNEL_MESSAGE_LIMIT)?;
                        let end = reply["page"]["through"].as_u64();
                        let next = reply["page"]["nextAfter"].as_u64();
                        if let Some(end) = end
                            && next.is_some_and(|next| next < end)
                        {
                            paged_projection = Some((end, projection));
                        }
                        Ok(reply)
                    }
                    Some("snapshot") => {
                        let receipt = format!("{}:{}", lease.epoch, call["id"]);
                        record_snapshot(&runtime, &lease, receipt, params).await
                    }
                    #[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
                    Some("read") if check_path.is_some() => {
                        let path = check_path.as_ref().expect("long-check workspace");
                        assert_eq!(params, &long_check::request(&lease.item_id));
                        Ok(long_check::run(path))
                    }
                    Some("readSignals") if signal => {
                        assert_eq!(params["journal"], RUN);
                        assert_eq!(params["epoch"], lease.epoch);
                        assert_eq!(params["channel"], RELEASE);
                        if signal_published {
                            return Ok(json!({"recorded": null}));
                        }
                        wait_for(async || {
                            runtime
                                .status(SIGNAL_RUN)
                                .await
                                .expect("signal workflow started")
                        })
                        .await;
                        runtime
                            .send(SIGNAL_RUN, SUBSCRIBE, &params["key"], "subscribe")
                            .await
                            .expect("record the renderer's signal subscription");
                        wait_for(async || {
                            let steps = runtime
                                .steps(SIGNAL_RUN)
                                .await
                                .expect("signal wait checkpoints");
                            steps
                                .iter()
                                .any(|step| step.name == SUBSCRIBED && step.output.is_some())
                                .then_some(())
                        })
                        .await;
                        Ok(json!({"recorded": null}))
                    }
                    Some("setTimer") if timer => {
                        assert_eq!(params["journal"], RUN);
                        assert_eq!(params["epoch"], lease.epoch);
                        assert_eq!(params["durationMs"], TEN_MINUTES_MS);
                        assert_eq!(
                            params["key"],
                            json!([{"name": RUN}, {"name": "slow"}, {"name": "wait"}])
                        );
                        wait_for(async || {
                            runtime.status(TIMER_RUN).await.expect("timer workflow started")
                        })
                        .await;
                        runtime
                            .send(TIMER_RUN, ARM_TIMER, &params["durationMs"], "arm")
                            .await
                            .expect("arm the renderer's timer");
                        let armed = wait_for(async || timer_checkpoint(&runtime).await).await;
                        // Keep the timer bead open until the separately claimed bead finishes.
                        wait_for(async || {
                            (runtime.status(INDEPENDENT_RUN).await.expect("independent bead status")
                                == Some(RunStatus::Succeeded))
                                .then_some(())
                        })
                        .await;
                        Ok(json!({"status": "new", "fireAt": armed.completed_at.expect("timer deadline")}))
                    }
                    Some("propose" | "hold") if scope_retry.is_some() => {
                        let (explicit, recovering) = scope_retry.expect("scope retry fixture");
                        Ok(scope_retirement_recovery::answer_effect(
                            &runtime, &lease, call, explicit, recovering,
                        ).await)
                    }
                    Some("propose" | "hold") if callback == "effect-result" => {
                        assert_eq!(params["journal"], RUN);
                        assert_eq!(params["epoch"], lease.epoch);
                        assert_eq!(params["key"], json!([{"name": RUN}, {"name": "ship"}]));
                        let projection = durable_projection(&runtime).await;
                        let outcome = projection.entries().iter().find(|entry| {
                            entry["kind"] == "outcome" && entry["key"] == params["key"]
                        }).expect("the fixture's committed effect outcome");
                        assert_eq!(outcome["payload"]["outcomeId"], "existing-outcome");
                        assert_eq!(outcome["payload"]["status"], "done");
                        if method == Some("propose") {
                            assert_eq!(params["tool"], json!({"name": "sink", "binding": "callback-test"}));
                            assert_eq!(params["input"], "already applied");
                            Ok(json!({"status": "existing", "stage": "done", "operationId": "existing-operation"}))
                        } else {
                            Ok(json!({"stage": "done"}))
                        }
                    }
                    Some("turn") if codex.is_some() => {
                        let (worktrees, old_checkout) = codex.as_ref().expect("Codex fixture");
                        if !paused_first_turn {
                            paused_first_turn = true;
                            // The child has sent its first request, but the host has yet to check
                            // admission. Order an operator pause before that check.
                            let mut forged = params.clone();
                            forged["input"] = json!("different input");
                            assert_eq!(
                                admit_scripted_turn(
                                    &runtime,
                                    &lease,
                                    &forged,
                                    durable_projection(&runtime).await
                                )
                                .await
                                .expect_err("frozen input substitution is refused"),
                                ("invalid", "turn does not match committed input or policy")
                            );
                            let stale = durable_projection(&runtime).await;
                            let pause = record_operator_command(&runtime, &lease, "pause").await;
                            assert!(matches!(
                                admit_scripted_turn(&runtime, &lease, params, stale).await?,
                                GuardedAdmission::Declined(TurnDecline::Refold)
                            ));
                            let result = finish_scripted_turn(
                                &runtime,
                                &lease,
                                params,
                                worktrees,
                                old_checkout,
                            )
                            .await?;
                            assert_eq!(
                                result,
                                json!({ "status": "paused", "commandSeq": pause["seq"] })
                            );
                            assert!(
                                runtime
                                    .ledger()
                                    .attempts(RUN)
                                    .await
                                    .expect("usage before resume")
                                    .is_empty()
                            );
                            assert!(
                                !worktrees
                                    .path(RUN, &checkout_for(lease.epoch))
                                    .try_exists()
                                    .expect("check whether a paused turn obtained a checkout")
                            );
                            record_operator_command(&runtime, &lease, "resume").await;
                            return Ok(result);
                        }
                        finish_scripted_turn(&runtime, &lease, params, worktrees, old_checkout)
                            .await
                    }
                    Some("append") => {
                        assert_eq!(params["journal"], lease.item_id);
                        assert_eq!(params["epoch"], lease.epoch);
                        let receipt = format!("{}:{}", lease.epoch, call["id"]);
                        let entries = params["entries"].as_array().expect("renderer entries");
                        assert!(entries.iter().all(|entry| matches!(
                            entry["kind"].as_str(),
                            Some("read" | "settle" | "delivery" | "error")
                        ) || (scope_retry.is_some() && RecoveryCut::ScopeRetirement.matches(entry))));
                        let request = Request::append(receipt, lease.clone(), entries.clone());
                        if crashed
                            .as_ref()
                            .is_some_and(|(_, cut)| entries.iter().any(|entry| cut.matches(entry)))
                        {
                            let (worker, cut) = crashed.take().expect("selected crash cut");
                            let receipt = request.receipt.clone();
                            runtime
                                .send(RUN, TOPIC, request, &receipt)
                                .await
                                .expect("send append to the worker that will die");
                            assert_crash_at(worker.crash_output().await, cut.checkpoint());
                            return Err((
                                "unavailable",
                                "Durare worker died before acknowledgement",
                            ));
                        }
                        let reply = send(&runtime, request).await;
                        if reply.entry_too_large {
                            return Err(("invalid", "Journal entry exceeds the fold frame limit"));
                        }
                        match reply.entries {
                            Some(entries) => Ok(json!({ "entries": entries })),
                            None => Err(("stale-epoch", "bead lease has been replaced")),
                        }
                    }
                    _ => Err(("invalid", "recovery test host does not serve this method")),
                }
            })
        })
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
    let SignalDelivery { key, messages } = runtime
        .result(SIGNAL_RUN)
        .await
        .expect("durable signal receive");
    let reply = send(
        runtime,
        Request {
            receipt: "received-release".into(),
            lease: lease.clone(),
            snapshot_up_to: None,
            entries: vec![json!({
                "key": key,
                "kind": "signal",
                "payload": {"channel": RELEASE, "cursor": messages.len(), "messages": messages},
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
    claim_run(graph, claimant, RUN).await
}

async fn claim_run(graph: &SqliteStore, claimant: &str, run: &str) -> Lease {
    graph
        .claim(
            Actor::agent(claimant),
            claimant.into(),
            run.into(),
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
    running_journal(runtime, RUN).await;
}

async fn running_journal(runtime: &Durare, run: &str) {
    wait_for(async || {
        (runtime.status(run).await.expect("worker status") == Some(RunStatus::Pending))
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
    assert_crash_at(output, CHECKPOINT);
}

fn assert_crash_at(output: Output, checkpoint: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.signal(), Some(libc::SIGKILL), "{stderr}");
    let expected = format!("failpoint {checkpoint}: killing the process");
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
            Some((first, RecoveryCut::Read)),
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
            snapshot_up_to: None,
            entries: vec![old_read],
        },
    )
    .await;
    assert!(
        refused.entries.is_none(),
        "an old epoch cannot write or receive a duplicate result"
    );

    let recovered =
        report(render(runtime.clone(), new_lease.clone(), Scenario::Recover, None).await);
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

    let reader = Arc::new(
        Durare::sqlite(&scratch.0.join("bead.sqlite"))
            .await
            .expect("reopen the finished Durare journal"),
    );
    let replay_run = render(reader.clone(), new_lease, Scenario::Replay, None).await;
    let [hello, first_fold, later_calls @ ..] = replay_run.calls.as_slice() else {
        panic!(
            "expected a replay handshake and fold: {:?}",
            replay_run.calls
        );
    };
    assert_eq!(hello["method"], "hello");
    assert_eq!(first_fold["method"], "fold");
    assert_eq!(first_fold["params"]["page"], json!({}));
    assert!(
        later_calls.iter().all(|call| call["method"] == "fold"),
        "replay attempted a write: {:?}",
        replay_run.calls
    );
    let replay = report(replay_run);
    let tree = json!(r#"{"a":29,"z":11,"zDone":1}"#);
    assert_eq!(recovered["tree"], tree, "{recovered}");
    assert_eq!(replay["tree"], tree, "{replay}");
    assert_eq!(replay["settled"], recovered["settled"], "{replay}");
    for field in [
        "evaluations",
        "callbacks",
        "errors",
        "storeErrors",
        "issues",
    ] {
        assert_eq!(replay[field], json!([]), "{replay}");
    }
    assert_eq!(reader.steps(RUN).await.expect("steps after replay"), steps);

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
    assert_eq!(recovered["tree"], uninterrupted["tree"]);
}

#[tokio::test]
async fn renderer_delivers_a_committed_settlement_after_durare_worker_death() {
    assert_callback_recovery(RecoveryCut::Settle, json!([]), json!(["a", "z"])).await;
}

#[tokio::test]
async fn renderer_does_not_repeat_a_committed_delivery_after_durare_worker_death() {
    assert_callback_recovery(RecoveryCut::Delivery, json!(["z"]), json!(["a"])).await;
}

#[tokio::test]
async fn renderer_does_not_redeliver_a_committed_scope_error_after_worker_death() {
    let error = json!({"name": "Error", "message": "fixture scope failure"});
    assert_committed_callback_recovery(
        "scope-error",
        RecoveryCut::ErrorDelivery,
        error.clone(),
        "error-count",
        json!({"key": [{"name": RUN}, {"name": "broken"}, {"name": "$error"}],
            "kind": "error", "payload": error}),
    )
    .await;
}

#[tokio::test]
async fn renderer_does_not_repeat_a_committed_advance_after_worker_death() {
    assert_committed_callback_recovery(
        "advance",
        RecoveryCut::AdvanceDelivery,
        json!("advance"),
        "advance-count",
        json!({"key": [{"name": RUN}, {"name": "$advance", "id": "next"}],
            "kind": "read", "payload": {"value": null}}),
    )
    .await;
}

#[tokio::test]
async fn renderer_does_not_redeliver_a_committed_effect_result_after_worker_death() {
    assert_committed_callback_recovery(
        "effect-result",
        RecoveryCut::ResultDelivery,
        json!({"status": "done", "value": "recorded receipt"}),
        "result-count",
        json!({"key": [{"name": RUN}, {"name": "ship"}], "kind": "outcome", "payload": {
            "status": "done", "outcomeId": "existing-outcome", "value": "recorded receipt",
        }}),
    )
    .await;
}

async fn assert_committed_callback_recovery(
    name: &'static str,
    cut: RecoveryCut,
    callback: Value,
    state: &str,
    mut trigger: Value,
) {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let lease = claim(&graph, "before-callback-delivery-crash").await;
    let epoch = lease.epoch;
    let first = Worker::with_failpoint(&scratch.0, Scenario::Baseline, Some(cut.checkpoint()));
    running(&runtime).await;
    if matches!(cut, RecoveryCut::ResultDelivery) {
        // Start from a host-owned outcome already in the Durare journal. The
        // renderer can reissue its stable request and recover the recorded outcome.
        let seeded = send(
            &runtime,
            Request::append(
                "existing-effect-outcome".into(),
                lease.clone(),
                vec![trigger.clone()],
            ),
        )
        .await;
        assert_eq!(seeded.into_entries().count(), 1);
    }
    let interrupted = report(
        render(
            runtime.clone(),
            lease,
            Scenario::Callback(name),
            Some((first, cut)),
        )
        .await,
    );
    assert_eq!(interrupted["callbacks"], json!([callback]), "{interrupted}");
    assert_eq!(interrupted["settled"], Value::Null, "{interrupted}");
    assert_eq!(
        interrupted["errors"],
        json!(["HostError: Durare worker died before acknowledgement"]),
        "{interrupted}"
    );
    let checkpoint = durable_projection(&runtime).await;
    let key = trigger["key"].clone();
    trigger["journal"] = json!(RUN);
    trigger["seq"] = json!(1);
    trigger["epoch"] = json!(epoch);
    assert_eq!(
        checkpoint.entries(),
        &[
            trigger,
            json!({"journal": RUN, "seq": 2, "epoch": epoch, "key": key,
            "kind": "delivery", "answers": 1, "payload": {"sets": [{"key": [
                {"name": RUN}, {"name": "$state", "id": state}
            ], "value": 1}]}}),
        ]
    );

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let recovered = claim(&graph, "after-callback-delivery-crash").await;
    let recovered_epoch = recovered.epoch;
    assert!(recovered_epoch > epoch);
    let second = Worker::start(&scratch.0, Scenario::Recover, false);
    let resumed = report(render(runtime.clone(), recovered, Scenario::Callback(name), None).await);
    assert_worker_finished(second.output().await);
    for field in [
        "callbacks",
        "evaluations",
        "errors",
        "issues",
        "storeErrors",
    ] {
        assert_eq!(resumed[field], json!([]), "{resumed}");
    }
    let result = json!({"status": "done", "output": 1});
    assert_eq!(resumed["settled"], result, "{resumed}");
    let finished = durable_projection(&runtime).await;
    assert_eq!(&finished.entries()[..2], checkpoint.entries());
    assert_eq!(
        &finished.entries()[2..],
        &[json!({
            "journal": RUN, "seq": 3, "epoch": recovered_epoch,
            "key": [{"name": RUN}, {"name": "$settle"}], "kind": "settle", "payload": result,
        })]
    );
}

async fn assert_callback_recovery(
    cut: RecoveryCut,
    before_callbacks: Value,
    after_callbacks: Value,
) {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let old_lease = claim(&graph, "before-callback-crash").await;
    let checkpoint_epoch = old_lease.epoch;
    let first = Worker::with_failpoint(&scratch.0, Scenario::Baseline, Some(cut.checkpoint()));
    running(&runtime).await;
    let interrupted = report(
        render(
            runtime.clone(),
            old_lease,
            Scenario::Baseline,
            Some((first, cut)),
        )
        .await,
    );
    assert_eq!(
        interrupted["settled"],
        Value::Null,
        "{cut:?}: {interrupted}"
    );
    assert_eq!(
        interrupted["evaluations"],
        json!(["z"]),
        "{cut:?}: {interrupted}"
    );
    assert_eq!(
        interrupted["callbacks"], before_callbacks,
        "{cut:?}: {interrupted}"
    );
    match cut {
        RecoveryCut::Settle => {
            assert_eq!(interrupted["errors"], json!([]), "{interrupted}");
            assert_eq!(
                interrupted["issues"],
                json!([{
                    "kind": "failed", "method": "append", "code": "unavailable",
                    "key": [{"name": RUN}, {"name": "z"}, {"name": "$settle"}],
                    "message": "Durare worker died before acknowledgement",
                }]),
                "{interrupted}"
            );
        }
        RecoveryCut::Delivery => {
            assert_eq!(interrupted["issues"], json!([]), "{interrupted}");
            assert_eq!(
                interrupted["errors"],
                json!(["HostError: Durare worker died before acknowledgement"]),
                "{interrupted}"
            );
        }
        RecoveryCut::Read
        | RecoveryCut::ErrorDelivery
        | RecoveryCut::AdvanceDelivery
        | RecoveryCut::ResultDelivery
        | RecoveryCut::ScopeRetirement => {
            unreachable!("not an onDone crash cut")
        }
    }
    assert_eq!(
        runtime.status(RUN).await.expect("crashed status"),
        Some(RunStatus::Pending)
    );

    let checkpoint = durable_projection(&runtime).await;
    let z_settlement = checkpoint
        .entries()
        .iter()
        .find(|entry| settle_for("z", entry))
        .expect("z settlement was committed at the crash cut");
    assert_eq!(z_settlement["epoch"], checkpoint_epoch);
    assert_eq!(
        z_settlement["payload"],
        json!({"status": "done", "output": 11})
    );
    let last_committed = checkpoint.entries().last().expect("checkpointed append");
    assert!(cut.matches(last_committed), "{cut:?}: {last_committed}");
    if matches!(cut, RecoveryCut::Delivery) {
        assert_eq!(last_committed["answers"], z_settlement["seq"]);
    }

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let new_lease = claim(&graph, "after-callback-crash").await;
    let recovered_epoch = new_lease.epoch;
    assert!(recovered_epoch > checkpoint_epoch);
    let second = Worker::start(&scratch.0, Scenario::Recover, false);
    let recovered = report(render(runtime.clone(), new_lease, Scenario::Recover, None).await);
    assert_worker_finished(second.output().await);
    assert_eq!(
        recovered["evaluations"],
        json!(["a"]),
        "{cut:?}: {recovered}"
    );
    let mut callbacks = recovered["callbacks"]
        .as_array()
        .expect("recovered callbacks")
        .clone();
    callbacks.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    assert_eq!(
        Value::Array(callbacks),
        after_callbacks,
        "{cut:?}: {recovered}"
    );
    assert_eq!(recovered["errors"], json!([]), "{cut:?}: {recovered}");
    assert_eq!(recovered["storeErrors"], json!([]), "{cut:?}: {recovered}");
    assert_eq!(recovered["issues"], json!([]), "{cut:?}: {recovered}");
    assert_eq!(
        recovered["settled"],
        json!({"status": "done", "output": {"a": 29, "z": 11}}),
        "{cut:?}: {recovered}"
    );

    let finished = durable_projection(&runtime).await;
    let entries = finished.entries();
    assert!(entries.starts_with(checkpoint.entries()));
    let deliveries: Vec<_> = entries
        .iter()
        .filter(|entry| entry["kind"] == "delivery")
        .collect();
    let matching: Vec<_> = deliveries
        .iter()
        .copied()
        .filter(|entry| {
            RecoveryCut::Delivery.matches(entry) || entry["answers"] == z_settlement["seq"]
        })
        .collect();
    let [z_delivery] = matching.as_slice() else {
        panic!("{cut:?}: expected one z delivery, got {matching:?}");
    };
    assert_eq!(z_delivery["key"], z_settlement["key"]);
    assert_eq!(z_delivery["answers"], z_settlement["seq"]);
    let delivery_epoch = if matches!(cut, RecoveryCut::Settle) {
        recovered_epoch
    } else {
        checkpoint_epoch
    };
    assert_eq!(z_delivery["epoch"], delivery_epoch);
    let count_key = json!([{"name": RUN}, {"name": "$state", "id": "z-done-count"}]);
    let counts: Vec<_> = deliveries
        .iter()
        .flat_map(|entry| entry["payload"]["sets"].as_array().expect("delivery sets"))
        .filter(|set| set["key"] == count_key)
        .map(|set| &set["value"])
        .collect();
    assert_eq!(counts, vec![&json!(1)], "{cut:?}: durable callback count");
    assert_eq!(
        runtime.status(RUN).await.expect("recovered status"),
        Some(RunStatus::Succeeded)
    );
}

#[tokio::test]
async fn four_durare_checkpoint_writers_share_one_sqlite_database() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let journals: Vec<_> = (1..=LOAD_WRITERS)
        .map(|index| format!("renderer-load-{index}"))
        .collect();
    for run in &journals {
        graph
            .create_item(
                Actor::agent("fixture"),
                format!("create:{run}"),
                Draft::new(run, "Renderer load writer"),
            )
            .await
            .expect("create a load writer's graph item");
    }
    let replaced = claim_run(&graph, "replaced-writer", &journals[0]).await;
    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);

    let mut workers = Vec::with_capacity(LOAD_WRITERS);
    for (index, run) in journals.iter().enumerate() {
        let lease = claim_run(&graph, run, run).await;
        if index == 0 {
            assert!(lease.epoch > replaced.epoch);
            assert_ne!(lease.acquisition, replaced.acquisition);
        }
        let config = LoadWriter {
            lease,
            replaced: (index == 0).then(|| replaced.clone()),
        };
        workers.push((config.lease.epoch, Worker::load_writer(&scratch.0, &config)));
    }

    let start_file = scratch.0.join(LOAD_START);
    let mut ready_paths: Vec<_> = journals
        .iter()
        .map(|run| load_ready(&scratch.0, run))
        .collect();
    tokio::time::timeout(WAIT, async {
        while !ready_paths.is_empty() {
            for (index, (_, worker)) in workers.iter_mut().enumerate() {
                let state = worker
                    .0
                    .as_mut()
                    .expect("load writer")
                    .try_wait()
                    .expect("inspect load writer startup");
                if state.is_some() {
                    let output = Worker(worker.0.take()).output().await;
                    panic!(
                        "{} exited before the start barrier ({}): {}",
                        journals[index],
                        output.status,
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            ready_paths.retain(|path| !path.exists());
            if !ready_paths.is_empty() {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("load writer start barrier timed out; missing markers: {ready_paths:?}")
    });

    let started = Instant::now();
    fs::write(start_file, b"").expect("release the common load writer start barrier");
    let mut epochs = Vec::with_capacity(LOAD_WRITERS);
    for (epoch, worker) in workers {
        assert_worker_finished(worker.output().await);
        epochs.push(epoch);
    }
    let elapsed = started.elapsed();
    let results = LOAD_WRITERS * RESULTS_PER_WRITER;
    eprintln!(
        "native checkpoint load: workers={LOAD_WRITERS} results={results} wall={:.1} ms rate={:.1} results/s (barrier release through worker exit)",
        elapsed.as_secs_f64() * 1_000.0,
        results as f64 / elapsed.as_secs_f64()
    );
    assert!(
        elapsed <= LOAD_WRITER_LIMIT,
        "load writers took {elapsed:?}"
    );

    for (run, epoch) in journals.iter().zip(epochs) {
        let projection = project_journal(&runtime, run).await;
        assert_eq!(projection.entries().len(), RESULTS_PER_WRITER + 1, "{run}");
        for (index, entry) in projection.entries()[..RESULTS_PER_WRITER]
            .iter()
            .enumerate()
        {
            let mut expected = load_result(run, index);
            expected["seq"] = json!(index + 1);
            expected["journal"] = json!(run);
            expected["epoch"] = json!(epoch);
            assert_eq!(entry, &expected, "{run} result {index}");
        }
        assert_eq!(
            projection.entries()[RESULTS_PER_WRITER],
            json!({"journal": run, "seq": RESULTS_PER_WRITER + 1, "epoch": epoch,
                "kind": "settle", "key": [{"name": run}, {"name": "$settle"}],
                "payload": {"status": "done", "output": RESULTS_PER_WRITER}}),
            "{run}"
        );
    }
}

fn load_result(run: &str, index: usize) -> Value {
    json!({"kind": "read", "key": [{"name": run}, {"name": "result", "id": index.to_string()}],
        "payload": {"value": index}})
}

async fn append_load_results(runtime: &Durare, directory: &Path, config: LoadWriter) {
    let run = config.lease.item_id.as_str();
    if let Some(replaced) = config.replaced {
        let refused = send(
            runtime,
            Request::append(
                "stale-acquisition".into(),
                replaced,
                vec![load_result(run, 0)],
            ),
        )
        .await;
        assert!(
            refused.entries.is_none(),
            "{run}: a replaced acquisition wrote"
        );
        assert!(
            !refused.entry_too_large,
            "{run}: expected an authority refusal"
        );
    }
    fs::write(load_ready(directory, run), b"")
        .expect("announce that the checkpoint writer is ready");
    let start = directory.join(LOAD_START);
    wait_for(async || start.exists().then_some(())).await;

    for index in 0..RESULTS_PER_WRITER {
        let reply = send(
            runtime,
            Request::append(
                format!("load:{index}"),
                config.lease.clone(),
                vec![load_result(run, index)],
            ),
        )
        .await;
        assert_eq!(reply.into_entries().count(), 1, "{run} result {index}");
    }
    let finished = send(
        runtime,
        Request::append(
            "load-finish".into(),
            config.lease.clone(),
            vec![
                json!({"kind": "settle", "key": [{"name": run}, {"name": "$settle"}],
                "payload": {"status": "done", "output": RESULTS_PER_WRITER}}),
            ],
        ),
    )
    .await;
    assert_eq!(finished.into_entries().count(), 1, "{run} terminal append");
}

#[tokio::test]
async fn native_renderer_recovers_one_thousand_turns_with_and_without_checkpoint() {
    let (scratch, graph, _, runtime) = setup().await;
    let lease = claim(&graph, "load-recovery").await;
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;

    // Use the same read, Advance marker, and delivery keys as M61 test 9.
    // Group history construction into real Durare append checkpoints and keep
    // it outside the openRoot-to-commit measurement.
    for batch in (0..LOAD_TURNS).step_by(LOAD_BATCH_TURNS) {
        let end = (batch + LOAD_BATCH_TURNS).min(LOAD_TURNS);
        let mut entries = Vec::with_capacity((end - batch) * 3);
        for turn in batch..end {
            let marker = json!([{"name": RUN}, {"name": "$advance", "id": "next"}, {"name": "$id", "id": turn.to_string()}]);
            entries.extend([
                json!({"kind": "read", "key": [{"name": RUN}, {"name": "turn", "id": turn.to_string()}],
                    "payload": {"value": turn + 1}}),
                json!({"kind": "read", "key": marker, "payload": {"value": null}}),
                json!({"kind": "delivery", "key": marker, "answers": turn * 3 + 2,
                    "payload": {"sets": [{"key": [{"name": RUN}, {"name": "$state", "id": "turn"}], "value": turn + 1}]}}),
            ]);
        }
        let committed = send(
            &runtime,
            Request::append(format!("load:{batch}"), lease.clone(), entries),
        )
        .await;
        assert_eq!(committed.into_entries().count(), (end - batch) * 3);
    }

    let head = (LOAD_TURNS * 3) as u64;
    let up_to = (LOAD_CHECKPOINT_TURN * 3) as u64;
    for checkpoint in [None, Some(up_to)] {
        if let Some(up_to) = checkpoint {
            let params = json!({"journal": RUN, "epoch": lease.epoch, "upTo": up_to,
                "state": {"format": SNAPSHOT_FORMAT}});
            assert_eq!(
                record_snapshot(&runtime, &lease, "load-checkpoint".into(), &params).await,
                Ok(Value::Null)
            );
        }
        let reader = Arc::new(
            Durare::sqlite(&scratch.0.join("bead.sqlite"))
                .await
                .expect("reopen the durable journal for native replay"),
        );
        let run = render(reader, lease.clone(), Scenario::RecoverLoad, None).await;
        let [hello, first, continuations @ ..] = run.calls.as_slice() else {
            panic!("expected hello and paged recovery: {:?}", run.calls);
        };
        assert_eq!(hello["method"], "hello");
        assert_eq!(first["method"], "fold");
        assert_eq!(first["params"]["page"], json!({}));
        assert!(!continuations.is_empty());
        assert!(
            continuations
                .iter()
                .all(|call| call["method"] == "fold" && call["params"]["page"]["through"] == head)
        );
        let recovered = report(run);
        assert_eq!(recovered["loadedEntries"], head, "{recovered}");
        assert_eq!(recovered["snapshotUpTo"], json!(checkpoint), "{recovered}");
        assert_eq!(recovered["evaluations"], json!([]), "{recovered}");
        assert_eq!(recovered["errors"], json!([]), "{recovered}");
        assert_eq!(recovered["issues"], json!([]), "{recovered}");
        assert_eq!(recovered["storeErrors"], json!([]), "{recovered}");
        assert_eq!(
            recovered["committed"]["state"],
            json!({"turns": LOAD_TURNS, "first": 1, "last": LOAD_TURNS}),
            "{recovered}"
        );
        assert_eq!(
            recovered["text"],
            format!("completed {LOAD_TURNS} turns, first result 1, last result {LOAD_TURNS}"),
            "{recovered}"
        );
        let total = recovered["committed"]["elapsedMs"]
            .as_f64()
            .expect("the replayed tree committed");
        let fold = recovered["foldMs"]
            .as_f64()
            .expect("the durable journal folded");
        eprintln!(
            "native load recovery: turns={LOAD_TURNS} checkpoint={checkpoint:?} fold={fold:.1} ms openRoot-to-commit={total:.1} ms limit={LOAD_RECOVERY_LIMIT_MS} ms"
        );
        assert!(
            (fold..=LOAD_RECOVERY_LIMIT_MS as f64).contains(&total),
            "{recovered}"
        );
    }

    assert_eq!(durable_projection(&runtime).await.head(), head);
    send(
        &runtime,
        Request::append(
            "load-finish".into(),
            lease,
            vec![json!({
                "kind": "settle", "key": [{"name": RUN}, {"name": "$settle"}],
                "payload": {"status": "done", "output": LOAD_TURNS},
            })],
        ),
    )
    .await;
    assert_worker_finished(worker.output().await);
}

async fn seed_large_history(runtime: &Durare, lease: &Lease) {
    let mut entries = vec![json!({
        "key": [{"name": RUN}, {"name": "z"}, {"name": "value"}],
        "kind": "read", "payload": {"value": 11},
    })];
    for index in 0..3 {
        entries.push(json!({
            "key": [{"name": RUN}, {"name": "padding"}, {"name": format!("read-{index}")}],
            "kind": "read",
            "payload": {"value": "x".repeat(3 * 1024 * 1024)},
        }));
    }
    // This command is host-owned and outside the scopes mounted by the renderer.
    entries.push(json!({
        "key": [{"name": RUN}, {"name": "padding"}],
        "kind": "command",
        "payload": {"command": "pause", "from": "operator"},
    }));
    let seeded = send(
        runtime,
        Request::append("seed-history".into(), lease.clone(), entries),
    )
    .await;
    assert_eq!(seeded.entries.expect("seeded journal").len(), 5);
}

#[tokio::test]
async fn native_renderer_pages_large_history_without_a_snapshot() {
    let (scratch, graph, _, runtime) = setup().await;
    let lease = claim(&graph, "without-snapshot").await;
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;
    seed_large_history(&runtime, &lease).await;

    let durable = durable_projection(&runtime).await;
    assert_eq!(durable.snapshot_up_to(), None);
    assert!(
        durable
            .fold(lease.epoch, None, None, CHANNEL_MESSAGE_LIMIT)
            .is_err()
    );

    let run = render(runtime, lease, Scenario::Recover, None).await;
    assert_initial_recovery_pages(&run);
    let recovered = report(run);
    assert_worker_finished(worker.output().await);
    assert_large_history_recovered(&recovered);
}

fn assert_initial_recovery_pages(run: &process::Run) {
    let fold: Vec<_> = run
        .calls
        .iter()
        .filter(|call| call["method"] == "fold")
        .collect();
    assert!(fold.len() >= 2);
    assert_eq!(fold[0]["params"]["page"], json!({}));
    assert_eq!(fold[1]["params"]["after"], 3);
    assert_eq!(fold[1]["params"]["page"], json!({"through": 5}));
}

fn assert_large_history_recovered(recovered: &Value) {
    assert_eq!(recovered["evaluations"], json!(["a"]), "{recovered}");
    assert_eq!(recovered["errors"], json!([]), "{recovered}");
    assert_eq!(recovered["storeErrors"], json!([]), "{recovered}");
    assert_eq!(
        recovered["settled"],
        json!({"status": "done", "output": {"a": 29, "z": 11}}),
        "{recovered}"
    );
}

#[tokio::test]
async fn native_renderer_pages_checkpointed_history_after_worker_death() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let old_lease = claim(&graph, "before-snapshot").await;
    let checkpoint = format!("checkpoint:after:{SNAPSHOT_OPERATION}");
    let first = Worker::with_failpoint(&scratch.0, Scenario::Baseline, Some(&checkpoint));
    running(&runtime).await;

    seed_large_history(&runtime, &old_lease).await;

    let params = json!({
        "journal": RUN, "epoch": old_lease.epoch, "upTo": 5,
        "state": {"format": SNAPSHOT_FORMAT, "entries": []},
    });
    assert_eq!(
        record_snapshot(&runtime, &old_lease, "interrupted-snapshot".into(), &params).await,
        Ok(Value::Null)
    );
    assert_crash_at(first.output().await, &checkpoint);

    let durable = durable_projection(&runtime).await;
    assert_eq!(durable.snapshot_up_to(), Some(5));
    assert_eq!(durable.entries()[4]["payload"]["command"], "pause");
    assert!(
        durable
            .fold(old_lease.epoch, None, None, CHANNEL_MESSAGE_LIMIT)
            .is_err()
    );
    let initial = durable
        .fold(
            old_lease.epoch,
            None,
            Some(FoldPage::default()),
            CHANNEL_MESSAGE_LIMIT,
        )
        .expect("fold the first page with its recovered checkpoint watermark");
    assert_eq!(
        initial["page"],
        json!({"through": 5, "nextAfter": 3, "snapshotUpTo": 5})
    );
    assert!(initial.get("snapshot").is_none());
    let resumed = durable
        .fold(
            old_lease.epoch,
            Some(3),
            Some(FoldPage { through: Some(5) }),
            CHANNEL_MESSAGE_LIMIT,
        )
        .expect("fold the remaining committed entries at the pinned horizon");
    assert_eq!(resumed["entries"][1]["kind"], "command");
    assert_eq!(resumed["page"], json!({"through": 5, "nextAfter": 5}));

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let new_lease = claim(&graph, "after-snapshot").await;
    assert!(new_lease.epoch > old_lease.epoch);
    let second = Worker::start(&scratch.0, Scenario::Recover, false);
    let mut stale = params;
    stale["upTo"] = json!(0);
    assert_eq!(
        record_snapshot(&runtime, &old_lease, "stale-snapshot".into(), &stale).await,
        Err(("stale-epoch", "bead lease has been replaced"))
    );
    let run = render(runtime.clone(), new_lease, Scenario::Recover, None).await;
    assert_initial_recovery_pages(&run);
    let recovered = report(run);
    assert_worker_finished(second.output().await);
    assert_large_history_recovered(&recovered);
    let durable = durable_projection(&runtime).await;
    assert_eq!(durable.snapshot_up_to(), Some(5));
    assert_eq!(durable.entries()[4]["kind"], "command");
}

// needs_sandbox
#[cfg(all(target_os = "linux", feature = "sandbox-tests"))]
#[tokio::test]
async fn another_renderer_bead_commits_while_a_confined_check_is_running() {
    support::require_sandbox();
    long_check::exercise().await;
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

#[tokio::test]
async fn renderer_reads_offline_signals_once_in_order_after_durare_restart() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let before = claim(&graph, "before-offline-signals").await;
    let cut = "checkpoint:after:renderer-subscribed";
    let first = Worker::with_failpoint(&scratch.0, Scenario::OfflineSignals, Some(cut));
    wait_for(async || runtime.status(SIGNAL_RUN).await.expect("receiver exists")).await;
    let key = json!([{"name": RUN}, {"name": "slow"}, {"name": RELEASE}]);
    runtime
        .send(SIGNAL_RUN, SUBSCRIBE, &key, "subscribe")
        .await
        .expect("subscribe the renderer scope");
    assert_crash_at(first.crash_output().await, cut);

    let expected = json!(["first message", "second message"]);
    for (receipt, message) in [
        ("first", "first message"),
        ("first", "first message"),
        ("second", "second message"),
    ] {
        runtime
            .send(SIGNAL_RUN, RELEASE, message, receipt)
            .await
            .expect("post while the reader process is down");
    }
    assert_eq!(
        runtime
            .status(SIGNAL_RUN)
            .await
            .expect("reader remains pending"),
        Some(RunStatus::Pending)
    );

    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let lease = claim(&graph, "after-offline-signals").await;
    assert!(lease.epoch > before.epoch);
    let worker = Worker(Some(
        Worker::command(&scratch.0, Scenario::OfflineSignals, None)
            .env("ATOMIC_TEST_RENDERER_RECOVER", "1")
            .spawn()
            .expect("restart the Durare worker"),
    ));
    let observed = report(render(runtime.clone(), lease, Scenario::OfflineSignals, None).await);
    assert_worker_finished(worker.output().await);
    assert_eq!(observed["errors"], json!([]), "{observed}");
    assert_eq!(observed["storeErrors"], json!([]), "{observed}");
    assert_eq!(
        observed["settled"],
        json!({"status": "done", "output": {"slow": expected}}),
        "{observed}"
    );
    let steps = runtime.steps(RUN).await.expect("journal checkpoints");
    let signals: Vec<_> = admissions(&steps)
        .flat_map(Admission::into_entries)
        .filter(|entry| entry["kind"] == "signal")
        .collect();
    assert_eq!(signals.len(), 1, "{signals:?}");
    assert_eq!(signals[0]["key"], key);
    assert_eq!(
        signals[0]["payload"],
        json!({"channel": RELEASE, "cursor": 2, "messages": expected})
    );
}

#[tokio::test]
async fn renderer_sibling_settles_while_a_ten_minute_durare_sleep_waits() {
    let (scratch, graph, _, _) = setup().await;
    let runtime = Arc::new(
        Durare::open(
            &Database::Sqlite(scratch.0.join("bead.sqlite")),
            None,
            DEFAULT_VERSION,
            LIVENESS_PROJECT,
        )
        .await
        .expect("open the shared liveness project"),
    );
    let lease = claim(&graph, "timer-fixture").await;
    let worker = Worker::liveness_bead(&scratch.0, RUN, Scenario::Timer);
    running(&runtime).await;
    graph
        .create_item(
            Actor::agent("fixture"),
            "create-independent".into(),
            Draft::new(INDEPENDENT_RUN, "Independent renderer"),
        )
        .await
        .expect("create independent bead on the same SQLite file");
    let independent_lease = claim_run(&graph, "independent-fixture", INDEPENDENT_RUN).await;
    let independent_worker = Worker::liveness_bead(&scratch.0, INDEPENDENT_RUN, Scenario::Baseline);
    running_journal(&runtime, INDEPENDENT_RUN).await;
    for run in [RUN, INDEPENDENT_RUN] {
        let record = runtime
            .own_run_record(run)
            .await
            .expect("read liveness run ownership")
            .expect("run belongs to the shared project");
        assert_eq!(record.executor, run);
    }

    let timer_renderer = tokio::spawn(render(runtime.clone(), lease, Scenario::Timer, None));
    let timer = wait_for(async || timer_checkpoint(&runtime).await).await;
    assert_eq!(
        runtime.status(TIMER_RUN).await.expect("armed timer status"),
        Some(RunStatus::Pending)
    );
    let independent =
        report(render(runtime.clone(), independent_lease, Scenario::Baseline, None).await);
    assert_worker_finished(independent_worker.output().await);
    assert_eq!(independent["errors"], json!([]), "{independent}");
    assert_eq!(independent["storeErrors"], json!([]), "{independent}");
    assert_eq!(
        independent["settled"],
        json!({"status": "done", "output": {"a": 29, "z": 11}}),
        "{independent}"
    );
    let independent_journal = project_journal(&runtime, INDEPENDENT_RUN).await;
    let independent_settle = independent_journal
        .entries()
        .last()
        .expect("bead settlement");
    assert_eq!(independent_settle["kind"], "settle");
    assert_eq!(
        independent_settle["key"],
        json!([{"name": INDEPENDENT_RUN}, {"name": "$settle"}])
    );
    assert_eq!(independent_settle["payload"], independent["settled"]);

    let observed = report(timer_renderer.await.expect("join timer renderer"));
    assert_worker_finished(worker.output().await);
    assert_eq!(observed["errors"], json!([]), "{observed}");
    assert_eq!(observed["storeErrors"], json!([]), "{observed}");
    assert_eq!(
        observed["settled"],
        json!({"status": "done", "output": {"fast": "fast done"}}),
        "{observed}"
    );

    assert_eq!(timer.error, None);
    assert!(timer.output.is_some(), "the wake deadline was recorded");
    let armed_at = timer.started_at.expect("timer arm time");
    let fire_at = timer.completed_at.expect("timer wake deadline");
    let steps = runtime.steps(RUN).await.expect("journal checkpoints");
    let (committed_at, fast) = steps
        .iter()
        .filter(|step| step.name == ADMIT)
        .find_map(|step| {
            let output = step
                .output
                .as_ref()
                .expect("journal append checkpoint output");
            let reply: Admission =
                serde_json::from_value(output.clone()).expect("recorded admission");
            reply
                .into_entries()
                .find(|entry| settle_for("fast", entry))
                .map(|entry| (step.completed_at.expect("fast commit time"), entry))
        })
        .expect("durable fast settlement");
    assert!(armed_at <= committed_at && committed_at < fire_at);
    let delay_ms = committed_at - armed_at;
    assert!(
        delay_ms <= TIMER_SIBLING_LIMIT_MS,
        "fast settlement took {delay_ms} ms after arming"
    );
    let durable = durable_projection(&runtime).await;
    let [fast_settle, fast_delivery, root_settle] = durable.entries() else {
        panic!(
            "expected only the fast settlement, delivery and root settlement: {:?}",
            durable.entries()
        );
    };
    assert_eq!(fast_settle, &fast);
    assert_eq!(
        fast_settle["payload"],
        json!({"status": "done", "output": "fast done"})
    );
    assert_eq!(fast_delivery["kind"], "delivery");
    assert_eq!(fast_delivery["key"], fast_settle["key"]);
    assert_eq!(fast_delivery["answers"], fast_settle["seq"]);
    assert_eq!(root_settle["kind"], "settle");
    assert_eq!(
        root_settle["key"],
        json!([{"name": RUN}, {"name": "$settle"}])
    );
    assert_eq!(root_settle["payload"], observed["settled"]);
    assert_eq!(
        runtime.status(RUN).await.expect("root status"),
        Some(RunStatus::Succeeded)
    );
    // The worker drains and aborts the pending child after the root finishes.
    assert_eq!(
        runtime.status(TIMER_RUN).await.expect("timer status"),
        Some(RunStatus::Pending)
    );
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

async fn record_operator_command(runtime: &Durare, lease: &Lease, action: &str) -> Value {
    let reply = send(
        runtime,
        Request::append(
            format!("operator-{action}:{}", lease.epoch),
            lease.clone(),
            vec![json!({
                "kind": "command", "key": [{ "name": RUN }],
                "payload": { "command": action, "from": "operator" },
            })],
        ),
    )
    .await;
    reply
        .into_entries()
        .next()
        .expect("operator command was committed")
}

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

async fn admit_scripted_turn(
    runtime: &Durare,
    lease: &Lease,
    params: &Value,
    projection: Projection,
) -> Result<GuardedAdmission<TurnDecline>, HostError> {
    let authority = TurnAuthority::new(lease.clone(), RUN.into(), projection, params.clone())
        .map_err(|_| ("invalid", "turn does not match its lease"))?;
    let cap = Caps {
        tokens: 256,
        millis: 2_000,
        micro_usd: None,
    };
    let bound = Charge {
        tokens: 32,
        millis: 100,
        micro_usd: 0,
    };
    let request = UsageRequest {
        id: String::new(),
        run: RUN.into(),
        model: "pinned-model".into(),
        chain: vec![Scope::run(RUN, cap), Scope::atom(RUN, 1, cap)],
        reserve: bound,
        maximum: bound,
        turn: true,
        longest: Some(1_000),
    };
    match authority.admit(&runtime.ledger(), request).await {
        Ok(admission) => Ok(admission),
        Err(DurableError::Parked { .. }) => Err(("stale-epoch", "bead lease has been replaced")),
        Err(DurableError::Failed(_)) => {
            Err(("invalid", "turn does not match committed input or policy"))
        }
        Err(error) => panic!("guarded ledger admission: {error}"),
    }
}

async fn finish_scripted_turn(
    runtime: &Durare,
    lease: &Lease,
    params: &Value,
    worktrees: &Worktrees,
    old_checkout: &Path,
) -> Result<Value, HostError> {
    if params["journal"] != RUN
        || params["epoch"] != lease.epoch
        || params["key"] != codex_key("$turn", "2")
    {
        return Err(("invalid", "invalid scripted turn request"));
    }
    let projection = durable_projection(runtime).await;
    let (request, attempt) = match admit_scripted_turn(runtime, lease, params, projection).await? {
        GuardedAdmission::Declined(TurnDecline::Paused(seq)) => {
            return Ok(json!({ "status": "paused", "commandSeq": seq }));
        }
        GuardedAdmission::Declined(TurnDecline::Cancelled) => {
            return Ok(json!({ "status": "cancelled" }));
        }
        GuardedAdmission::Declined(TurnDecline::Existing) => {
            return Ok(json!({ "status": "existing" }));
        }
        GuardedAdmission::Declined(TurnDecline::Refold) => {
            return Err(("unavailable", "journal advanced during turn admission"));
        }
        GuardedAdmission::Ledger(UsageAdmission::Refused { .. }) => {
            return Ok(json!({ "status": "parked" }));
        }
        GuardedAdmission::Ledger(UsageAdmission::Admitted {
            request, attempt, ..
        }) => (request, attempt),
    };
    let mut duplicate = params.clone();
    duplicate["key"][2] = json!({ "id": "2", "name": "$turn" });
    assert!(matches!(
        admit_scripted_turn(
            runtime,
            lease,
            &duplicate,
            durable_projection(runtime).await
        )
        .await?,
        GuardedAdmission::Declined(TurnDecline::Existing)
    ));
    let authority = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(runtime).await,
        params.clone(),
    )
    .expect("the reserved renderer turn has usable parameters");
    assert_eq!(
        authority
            .dispatch_state(runtime)
            .await
            .expect("read before dispatch"),
        Some(DispatchState::Reserved)
    );
    assert!(
        authority
            .begin_dispatch(
                runtime,
                &request,
                attempt + 1,
                "scripted-fork",
                "opaque-input",
                false
            )
            .await
            .is_err()
    );
    assert_eq!(
        authority
            .begin_dispatch(
                runtime,
                &request,
                attempt,
                "scripted-fork",
                "opaque-input",
                false,
            )
            .await
            .expect("persist the handoff before the scripted turn"),
        None
    );
    assert!(
        authority
            .begin_dispatch(
                runtime,
                &request,
                attempt,
                "scripted-fork",
                "different-input",
                false
            )
            .await
            .is_err()
    );
    assert!(
        authority
            .begin_dispatch(
                runtime,
                &request,
                attempt,
                "scripted-fork",
                "different-input",
                true
            )
            .await
            .is_err()
    );
    assert_eq!(
        authority
            .begin_dispatch(
                runtime,
                &request,
                attempt,
                "scripted-fork",
                "opaque-input",
                true,
            )
            .await
            .expect("only the original definitely unsent call can retry"),
        None
    );
    assert_eq!(
        authority
            .dispatch_state(runtime)
            .await
            .expect("read after dispatch"),
        Some(DispatchState::MayHaveSent {
            attempt,
            thread_id: "scripted-fork".into(),
            input_id: "opaque-input".into(),
        })
    );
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
            snapshot_up_to: None,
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
    runtime
        .ledger()
        .settle(
            &request,
            attempt,
            Settlement::Reported {
                input_tokens: 11,
                output_tokens: 7,
                millis: 25,
                micro_usd: 0,
            },
        )
        .await
        .expect("settle the single guarded reservation");
    Ok(json!({"status": "started"}))
}

async fn seed_first_turn(runtime: &Durare, lease: &Lease) -> Value {
    let spec = json!({"model": "pinned-model", "worktree": CODEX_WORKTREE, "sandbox": "read-only", "instructions": ""});
    let inputs = send(runtime, Request::append("first-turn-input".into(), lease.clone(), vec![
        json!({ "kind": "read", "key": [{"name": RUN}, {"name": "coder"}, {"name": "$thread"}], "payload": { "value": spec } }),
        json!({ "kind": "read", "key": codex_key("$input", "1"), "payload": { "value": { "input": "recorded task", "reserveTokens": 64 } } }),
    ])).await;
    assert_eq!(inputs.into_entries().count(), 2);
    json!({
        "journal": RUN, "epoch": lease.epoch, "key": codex_key("$turn", "1"),
        "agent": spec, "input": "recorded task", "reserveTokens": 64,
    })
}

#[tokio::test]
async fn only_the_current_holder_can_reconcile_an_exact_hosted_turn_observation() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let lease = claim(&graph, "observed-turn-before").await;
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;
    let mut params = seed_first_turn(&runtime, &lease).await;
    let old = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(&runtime).await,
        params.clone(),
    )
    .expect("initial holder authority");
    let GuardedAdmission::Ledger(UsageAdmission::Admitted {
        request, attempt, ..
    }) = admit_scripted_turn(
        &runtime,
        &lease,
        &params,
        durable_projection(&runtime).await,
    )
    .await
    .expect("reserve the turn")
    else {
        panic!("expected a reserved turn");
    };
    let observed = ObservedTurn {
        attempt,
        thread_id: "hosted-thread".into(),
        input_id: "opaque-client-input".into(),
        turn_id: "transcript-turn".into(),
    };
    assert_eq!(old.request_id().expect("turn request ID"), request);
    assert!(
        !old.record_observed_turn(runtime.as_ref(), &request, &observed)
            .await
            .expect("a reservation alone is not a submission")
    );
    assert_eq!(
        old.begin_dispatch(
            runtime.as_ref(),
            &request,
            attempt,
            &observed.thread_id,
            &observed.input_id,
            false
        )
        .await
        .expect("commit the handoff"),
        None
    );
    // A possible send can outlive the meter and the holder. Advance the journal
    // with a pause, then let a fresh holder reconcile its transcript evidence.
    runtime
        .ledger()
        .settle(&request, attempt, Settlement::Unknown)
        .await
        .expect("the old meter could not account for provider usage");
    let usage = runtime
        .ledger()
        .attempts(RUN)
        .await
        .expect("uncertain attempt");
    record_operator_command(&runtime, &lease, "pause").await;
    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let lease = claim(&graph, "observed-turn-after").await;
    assert!(matches!(
        old.record_observed_turn(runtime.as_ref(), &request, &observed)
            .await,
        Err(DurableError::Parked { .. })
    ));

    let reopened = Durare::sqlite(&scratch.0.join("bead.sqlite"))
        .await
        .expect("reopen the journal database");
    params["epoch"] = json!(lease.epoch);
    let fresh = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(&reopened).await,
        params.clone(),
    )
    .expect("replacement holder authority");
    assert!(
        fresh
            .record_observed_turn(&reopened, "another request", &observed)
            .await
            .is_err()
    );
    let record = async |evidence: &ObservedTurn| {
        fresh
            .record_observed_turn(&reopened, &request, evidence)
            .await
            .expect("check hosted evidence")
    };
    for wrong in [
        ObservedTurn {
            attempt: attempt + 1,
            ..observed.clone()
        },
        ObservedTurn {
            thread_id: "another thread".into(),
            ..observed.clone()
        },
        ObservedTurn {
            input_id: "another input".into(),
            ..observed.clone()
        },
    ] {
        assert!(!record(&wrong).await);
    }
    assert_eq!(
        fresh
            .dispatch_state(&reopened)
            .await
            .expect("read uncertain handoff"),
        Some(DispatchState::MayHaveSent {
            attempt,
            thread_id: observed.thread_id.clone(),
            input_id: observed.input_id.clone(),
        })
    );
    assert!(
        !fresh
            .release_undispatched(&reopened, &request, attempt)
            .await
            .expect("lack of hosted evidence cannot release a possible send")
    );

    // Inject the exact hosted identity as fixture evidence. The transcript
    // search itself belongs to the hosted Codex runtime.
    assert!(record(&observed).await, "record the exact match");
    assert!(record(&observed).await, "replay the same match");
    let conflict = ObservedTurn {
        turn_id: "conflicting turn".into(),
        ..observed.clone()
    };
    assert!(!record(&conflict).await, "preserve the original match");
    assert_eq!(
        fresh
            .dispatch_state(&reopened)
            .await
            .expect("read committed observation"),
        Some(DispatchState::Observed(observed.clone()))
    );
    assert!(
        !fresh
            .release_undispatched(&reopened, &request, attempt)
            .await
            .expect("an observed turn was dispatched")
    );

    record_operator_command(&runtime, &lease, "resume").await;
    let projection = durable_projection(&reopened).await;
    assert_eq!(
        admit_scripted_turn(&reopened, &lease, &params, projection)
            .await
            .expect("check another admission"),
        GuardedAdmission::Declined(TurnDecline::Existing)
    );
    let resumed = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(&reopened).await,
        params,
    )
    .expect("resumed holder authority");
    assert!(
        resumed
            .begin_dispatch(
                &reopened,
                &request,
                attempt,
                &observed.thread_id,
                &observed.input_id,
                true
            )
            .await
            .is_err(),
        "an observed turn cannot be resent"
    );
    assert_eq!(
        reopened
            .ledger()
            .attempts(RUN)
            .await
            .expect("preserved usage"),
        usage
    );
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].request, request);
    assert_eq!(usage[0].state, "reserved");
    assert_eq!(usage[0].charged.tokens, 32);

    send(
        &runtime,
        Request::append(
            "observed-finish".into(),
            lease,
            vec![json!({
                "kind": "settle", "key": [{"name": RUN}, {"name": "$settle"}],
                "payload": {"status": "done", "output": null},
            })],
        ),
    )
    .await;
    assert_worker_finished(worker.output().await);
}

#[tokio::test]
async fn a_cancelled_renderer_scope_never_reserves_usage() {
    let (scratch, graph, _, runtime) = setup().await;
    let lease = claim(&graph, "cancelled-renderer").await;
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;
    let params = seed_first_turn(&runtime, &lease).await;
    record_operator_command(&runtime, &lease, "cancel").await;
    record_operator_command(&runtime, &lease, "resume").await;
    let result = admit_scripted_turn(
        &runtime,
        &lease,
        &params,
        durable_projection(&runtime).await,
    )
    .await
    .expect("a typed terminal refusal");
    assert_eq!(result, GuardedAdmission::Declined(TurnDecline::Cancelled));
    assert!(
        runtime
            .ledger()
            .attempts(RUN)
            .await
            .expect("read ledger")
            .is_empty()
    );
    assert_eq!(
        send(
            &runtime,
            Request::append(
                "cancelled-finish".into(),
                lease,
                vec![json!({
                    "kind": "settle", "key": [{"name": RUN}, {"name": "$settle"}],
                    "payload": {"status": "failed", "output": "cancelled"},
                })]
            )
        )
        .await
        .into_entries()
        .count(),
        1
    );
    assert_worker_finished(worker.output().await);
}

#[tokio::test]
async fn renderer_releases_and_retries_only_an_attempt_closed_before_send() {
    let (scratch, graph, elapsed, runtime) = setup().await;
    let lease = claim(&graph, "rearmed-renderer").await;
    let worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;
    let mut params = seed_first_turn(&runtime, &lease).await;
    let old = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(&runtime).await,
        params.clone(),
    )
    .expect("build first authority");
    let GuardedAdmission::Ledger(UsageAdmission::Admitted {
        request,
        attempt: 1,
        ..
    }) = admit_scripted_turn(
        &runtime,
        &lease,
        &params,
        durable_projection(&runtime).await,
    )
    .await
    .expect("reserve the first attempt")
    else {
        panic!("expected the first reservation");
    };
    // A write on an unrelated scope advances the head after admission but before the send.
    assert_eq!(send(&runtime, Request::append("sibling-progress".into(), lease.clone(), vec![json!({
        "kind": "read", "key": [{"name": RUN}, {"name": "sibling"}, {"name": "progress"}],
        "payload": {"value": 1},
    })])).await.into_entries().count(), 1);
    let fenced = old
        .begin_dispatch(runtime.as_ref(), &request, 1, "thread", "input", false)
        .await;
    assert_eq!(
        fenced.expect("a typed refold response"),
        Some(TurnDecline::Refold)
    );
    elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
    let lease = claim(&graph, "replacement-renderer").await;
    assert!(matches!(
        old.release_undispatched(runtime.as_ref(), &request, 1)
            .await,
        Err(DurableError::Parked { .. })
    ));
    runtime
        .ledger()
        .settle(&request, 1, Settlement::Unknown)
        .await
        .expect("record the old meter's uncertain settlement");
    params["epoch"] = json!(lease.epoch);
    let fresh = TurnAuthority::new(
        lease.clone(),
        RUN.into(),
        durable_projection(&runtime).await,
        params.clone(),
    )
    .expect("build replacement authority");
    assert!(
        fresh
            .release_undispatched(runtime.as_ref(), &request, 1)
            .await
            .expect("release unused attempt")
    );
    assert!(
        fresh
            .release_undispatched(runtime.as_ref(), &request, 1)
            .await
            .expect("repeat the same release")
    );
    assert_eq!(
        fresh
            .dispatch_state(runtime.as_ref())
            .await
            .expect("read release marker"),
        Some(DispatchState::ClosedBeforeSend { attempt: 1 })
    );
    let after = runtime
        .ledger()
        .attempts(RUN)
        .await
        .expect("released usage");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].state, "released");
    assert_eq!(after[0].charged.tokens, 0);

    let GuardedAdmission::Ledger(UsageAdmission::Admitted {
        request: retried,
        attempt: 2,
        ..
    }) = admit_scripted_turn(
        &runtime,
        &lease,
        &params,
        durable_projection(&runtime).await,
    )
    .await
    .expect("rearm the released attempt")
    else {
        panic!("expected a second reservation");
    };
    assert_eq!(retried, request);
    assert!(
        fresh
            .begin_dispatch(runtime.as_ref(), &request, 1, "thread", "old", false)
            .await
            .is_err()
    );
    assert_eq!(
        fresh
            .begin_dispatch(runtime.as_ref(), &request, 2, "thread", "new", false)
            .await
            .expect("arm current attempt"),
        None
    );
    assert!(
        !fresh
            .release_undispatched(runtime.as_ref(), &request, 2)
            .await
            .expect("refuse ambiguous release")
    );
    assert_eq!(
        runtime
            .ledger()
            .attempts(RUN)
            .await
            .expect("active reservation")[1]
            .state,
        "reserved"
    );
    send(
        &runtime,
        Request::append(
            "rearmed-finish".into(),
            lease,
            vec![json!({
                "kind": "settle", "key": [{"name": RUN}, {"name": "$settle"}],
                "payload": {"status": "done", "output": null},
            })],
        ),
    )
    .await;
    assert_worker_finished(worker.output().await);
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
                snapshot_up_to: None,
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
            snapshot_up_to: None,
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
    assert_eq!(
        admit_scripted_turn(
            &runtime,
            &lease,
            &stale_turn,
            durable_projection(&runtime).await
        )
        .await
        .expect_err("an old lease cannot reserve usage"),
        ("stale-epoch", "bead lease has been replaced")
    );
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
    assert_eq!(turns.len(), 2, "{:?}", run.calls);
    for attempt in turns {
        assert_eq!(attempt["params"], expected);
    }
    let seen = report(run);
    assert_worker_finished(second.output().await);
    assert_eq!(seen["errors"], json!([]), "{seen}");
    assert_eq!(seen["storeErrors"], json!([]), "{seen}");
    let usage = runtime
        .ledger()
        .attempts(RUN)
        .await
        .expect("the guarded attempt");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].state, "settled");
    assert_eq!(usage[0].usage, Some((11, 7)));
    assert_eq!(usage[0].charged.tokens, 18);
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
    let wait = match std::env::var("ATOMIC_TEST_RENDERER_WAIT")
        .expect("worker wait scenario")
        .as_str()
    {
        "none" => JournalWait::None,
        "signal" => JournalWait::Signal(1),
        "offline-signals" => JournalWait::Signal(OFFLINE_SIGNALS),
        "timer" => JournalWait::Timer,
        value => panic!("unknown worker wait scenario {value}"),
    };
    let load: Option<LoadWriter> = std::env::var(LOAD_WRITER_ENV)
        .ok()
        .map(|config| serde_json::from_str(&config).expect("load writer configuration"));
    let named = std::env::var(JOURNAL_RUN_ENV).ok();
    let run = load
        .as_ref()
        .map(|config| config.lease.item_id.as_str())
        .or(named.as_deref())
        .unwrap_or(RUN)
        .to_owned();
    let project = match (load.is_some(), named.is_some()) {
        (true, _) => Some("renderer-load/test"),
        (false, true) => Some(LIVENESS_PROJECT),
        (false, false) => None,
    };
    let limit = if load.is_some() {
        LOAD_WRITER_LIMIT
    } else {
        Duration::from_secs(60)
    };
    tokio::time::timeout(limit, async {
        let database = path.join("bead.sqlite");
        let mut runtime = if let Some(project) = project {
            let runtime = Durare::open(
                &Database::Sqlite(database),
                Some(&run),
                DEFAULT_VERSION,
                project,
            )
            .await
            .expect("open the shared SQLite file under this bead's executor");
            assert_eq!(runtime.executor_id(), run);
            runtime
        } else {
            Durare::sqlite(&database).await.expect("open runtime")
        };
        runtime.register(RUN, journal);
        runtime.register(SIGNAL_RUN, wait_for_signal);
        runtime.register(TIMER_RUN, |ctx, (): ()| wait_for_timer(ctx));
        runtime.launch().await.expect("launch runtime");
        if recover {
            let pending = if matches!(wait, JournalWait::Signal(OFFLINE_SIGNALS)) {
                2
            } else {
                1
            };
            assert_eq!(runtime.recover().await.expect("recover bead"), pending);
        } else {
            runtime.start(RUN, &run, wait).await.expect("start bead");
        }
        if let Some(config) = load {
            append_load_results(&runtime, &path, config).await;
        }
        runtime
            .result::<Vec<Value>>(&run)
            .await
            .expect("bead output");
        runtime
            .shutdown(Duration::from_secs(3))
            .await
            .expect("shut down runtime");
    })
    .await
    .unwrap_or_else(|_| panic!("Durare worker {run} timed out after {limit:?}"));
}
