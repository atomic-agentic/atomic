// SPDX-License-Identifier: Apache-2.0

use super::{
    CHANNEL_MESSAGE_LIMIT, DurableRuntime, Durare, FoldPage, LEASE_TTL, Lease, Ordering, RUN,
    Request, RunStatus, Scenario, TOPIC, Value, Worker, assert_worker_finished, claim,
    durable_projection, json, process, running, send, setup,
};
use atomic_core::renderer_parent::{RendererTransport, Termination};
use serde_json::Map;
use sha2::{Digest, Sha256};
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

const ENTRY: &str = "atomic-renderer:///random-worker.mjs";
const SEED: u64 = 0x174e_51c4_8db0_b411;
const KILLS: u64 = 100;
const LIMIT: Duration = Duration::from_secs(240);
const OPERATION: &str = "random-worker-fixture-effect";

enum Mode {
    Arm,
    Baseline,
    Kill {
        worker: Option<Worker>,
        delay: Duration,
    },
    ReadAll,
    Finish,
    Replay,
}

fn effect_key() -> Value {
    json!([{"name": RUN}, {"name": "ship"}])
}

fn effect_tool() -> Value {
    json!({"name": "sink", "binding": "random-worker-fixture"})
}

fn outcome_payload() -> Value {
    json!({"status": "done", "outcomeId": OPERATION, "value": "accepted"})
}

async fn record_outcome(runtime: &Durare, lease: &Lease) {
    let outcome = json!({"kind": "outcome", "key": effect_key(), "payload": outcome_payload()});
    let reply = send(
        runtime,
        Request::append("campaign-fixture-sink".into(), lease.clone(), vec![outcome]),
    )
    .await;
    let [record] = reply
        .entries
        .as_deref()
        .expect("record one fixture outcome")
    else {
        panic!("expected one fixture outcome")
    };
    assert!(!record.existing);
}

fn read_key(id: u64) -> Value {
    json!([{"name": RUN}, {"name": "value", "id": id.to_string()}])
}

fn modules() -> Map<String, Value> {
    let mut capture: Value =
        serde_json::from_str(include_str!("renderer-graph.json")).expect("captured renderer graph");
    let mut modules = capture["modules"]
        .take()
        .as_object()
        .expect("captured modules")
        .clone();
    modules.insert(ENTRY.into(), include_str!("random_worker.mjs").into());
    modules
}

async fn kill(mut worker: Worker, delay: Duration) {
    tokio::time::sleep(delay).await;
    let child = worker.0.as_mut().expect("live campaign worker");
    assert!(
        child
            .try_wait()
            .expect("inspect Durare worker before kill")
            .is_none()
    );
    child.kill().expect("SIGKILL the live Durare worker");
    let killed = worker.crash_output().await;
    assert_eq!(killed.status.signal(), Some(libc::SIGKILL), "{killed:?}");
}

async fn ready(runtime: &Durare, lease: &Lease) {
    // The existing PENDING row can predate this process. A new fenced
    // acknowledgement proves that the replacement is processing work.
    let probe = Request::append(
        format!("campaign-ready:{}", lease.epoch),
        lease.clone(),
        vec![],
    );
    let reply = tokio::time::timeout(Duration::from_secs(5), send(runtime, probe))
        .await
        .expect("the replacement Durare worker must acknowledge its live lease");
    assert!(
        reply
            .entries
            .expect("live lease acknowledges readiness")
            .is_empty()
    );
}

async fn renderer(
    modules: &Map<String, Value>,
    runtime: &Durare,
    lease: &Lease,
    allowed: u64,
    mut mode: Mode,
) -> Option<Value> {
    let phase = match mode {
        Mode::Arm => "arm",
        Mode::Baseline => "baseline",
        Mode::Kill { .. } => "kill",
        Mode::ReadAll => "read-all",
        Mode::Finish => "finish",
        Mode::Replay => "replay",
    };
    let RendererTransport {
        process,
        mut writer,
        mut reader,
    } = process::spawn_graph(
        ENTRY,
        modules.clone(),
        json!({"NODE_ENV": "production", "JOURNAL": RUN, "EPOCH": lease.epoch.to_string(),
            "ALLOWED": allowed.to_string(), "TOTAL": KILLS.to_string(),
            "BASELINE": matches!(mode, Mode::Baseline).to_string()}),
    )
    .await
    .expect("start the campaign's native renderer");
    let mut report = None;
    let mut deliberate_cut = false;
    let mut armed = false;
    while let Some(frame) = reader.receive().await.expect("read native renderer RPC") {
        let call: Value = serde_json::from_str(&frame).expect("decode native renderer RPC");
        if let Some(value) = call.get("report") {
            report = Some(value.clone());
            break;
        }
        let method = call["method"].as_str().expect("renderer method");
        if matches!(mode, Mode::Replay) {
            assert!(
                matches!(method, "hello" | "fold"),
                "replay attempted {call}"
            );
        }
        let params = &call["params"];
        let result = match method {
            "hello" => json!({"protocol": 1, "host": "random-worker-fixture"}),
            "fold" => {
                if let Some(wait) = params["waitMs"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(wait.min(20))).await;
                }
                let page = params.get("page").map(|page| {
                    serde_json::from_value::<FoldPage>(page.clone()).expect("fold page")
                });
                let projection = durable_projection(runtime).await;
                projection
                    .fold(
                        lease.epoch,
                        params["after"].as_u64(),
                        page,
                        CHANNEL_MESSAGE_LIMIT,
                    )
                    .expect("fold the existing Durare checkpoint projection")
            }
            "propose" => {
                assert_eq!(
                    *params,
                    json!({"journal": RUN, "epoch": lease.epoch,
                    "key": effect_key(), "tool": effect_tool(), "input": "fixture delivery"})
                );
                if matches!(mode, Mode::Arm | Mode::Baseline) && !armed {
                    let input_hash =
                        format!("sha256:{:x}", Sha256::digest(params["input"].to_string()));
                    let pending = json!({"kind": "proposal", "key": effect_key(),
                        "payload": {"tool": effect_tool(), "inputHash": input_hash, "operationId": OPERATION}});
                    let reply = send(
                        runtime,
                        Request::append("campaign-arm".into(), lease.clone(), vec![pending]),
                    )
                    .await;
                    let [row] = reply
                        .entries
                        .as_deref()
                        .expect("admit the committed fake effect")
                    else {
                        panic!("expected one proposal")
                    };
                    assert!(!row.existing);
                    armed = true;
                    if matches!(mode, Mode::Arm) {
                        deliberate_cut = true;
                        break;
                    }
                    json!({"status": "new", "stage": "proposed", "operationId": OPERATION})
                } else {
                    let stage = if matches!(mode, Mode::Finish) {
                        "done"
                    } else {
                        "proposed"
                    };
                    json!({"status": "existing", "stage": stage, "operationId": OPERATION})
                }
            }
            "hold" => {
                assert!(
                    matches!(mode, Mode::Baseline | Mode::Finish),
                    "unexpected hold {call}"
                );
                assert_eq!(params["key"], effect_key());
                assert_eq!(params["held"], true);
                json!({"stage": "done"})
            }
            "append" => {
                assert_eq!(params["journal"], RUN);
                assert_eq!(params["epoch"], lease.epoch);
                let entries = params["entries"]
                    .as_array()
                    .expect("renderer append entries");
                let receipt = format!("campaign-{phase}:{}:{}", lease.epoch, call["id"]);
                let request = Request::append(receipt.clone(), lease.clone(), entries.clone());
                if let Mode::Kill { worker, delay } = &mut mode {
                    assert_eq!(
                        entries,
                        &[
                            json!({"kind": "read", "key": read_key(allowed), "payload": {"value": allowed}})
                        ]
                    );
                    // Queue real renderer work, then cut at an elapsed time drawn
                    // independently of the checkpoint status. Do not wait for a
                    // reply that a killed process may never produce.
                    runtime
                        .send(RUN, TOPIC, request, &receipt)
                        .await
                        .expect("queue the interrupted renderer append");
                    kill(worker.take().expect("own the interrupted worker"), *delay).await;
                    deliberate_cut = true;
                    break;
                }
                let reply = send(runtime, request).await;
                let recorded = reply
                    .entries
                    .expect("current lease records the renderer append");
                if entries.iter().any(|entry| entry["key"] == read_key(KILLS)) {
                    if matches!(mode, Mode::ReadAll) {
                        deliberate_cut = true;
                        break;
                    }
                    if matches!(mode, Mode::Baseline) {
                        record_outcome(runtime, lease).await;
                    }
                }
                json!({"entries": recorded})
            }
            other => panic!("unexpected native campaign RPC {other}: {call}"),
        };
        writer
            .send(&json!({"id": call["id"], "result": result}))
            .await
            .expect("reply to native renderer");
    }
    if deliberate_cut {
        process.cancel();
    }
    let exit = process.wait().await.expect("reap the native renderer");
    if deliberate_cut {
        assert_eq!(exit.termination, Termination::Cancelled, "{}", exit.stderr);
    } else {
        assert!(
            exit.status.success() && report.is_some(),
            "native renderer did not report: {}",
            exit.stderr
        );
    }
    report
}

fn check_prefix(entries: &[Value]) -> u64 {
    let (proposal, reads) = entries
        .split_first()
        .expect("the mounted effect was proposed");
    assert_eq!(proposal["kind"], "proposal");
    assert_eq!(proposal["key"], effect_key());
    assert_eq!(proposal["payload"]["operationId"], OPERATION);
    for (index, entry) in reads.iter().enumerate() {
        let id = 1 + index as u64;
        assert_eq!(entry["kind"], "read");
        assert_eq!(entry["key"], read_key(id));
        assert_eq!(entry["payload"], json!({"value": id}));
    }
    reads.len() as u64
}

async fn finish(
    modules: &Map<String, Value>,
    runtime: &Durare,
    lease: &Lease,
    worker: Worker,
) -> (Value, Vec<Value>) {
    let count = check_prefix(durable_projection(runtime).await.entries());
    if count < KILLS {
        assert!(
            renderer(modules, runtime, lease, KILLS, Mode::ReadAll)
                .await
                .is_none()
        );
    }
    assert_eq!(
        check_prefix(durable_projection(runtime).await.entries()),
        KILLS
    );
    record_outcome(runtime, lease).await;
    let report = renderer(modules, runtime, lease, KILLS, Mode::Finish)
        .await
        .expect("terminal renderer report");
    let entries = assert_terminal(runtime, worker, &report, 0).await;
    (report, entries)
}

async fn assert_terminal(
    runtime: &Durare,
    worker: Worker,
    report: &Value,
    evaluations: u64,
) -> Vec<Value> {
    assert_worker_finished(worker.output().await);
    let entries = durable_projection(runtime).await.entries().to_vec();
    assert_eq!(entries.len() as u64, KILLS + 4);
    let (prefix, tail) = entries.split_at((KILLS + 1) as usize);
    assert_eq!(check_prefix(prefix), KILLS);
    assert_eq!(tail[0]["kind"], "outcome");
    assert_eq!(tail[0]["key"], effect_key());
    assert_eq!(tail[0]["payload"], outcome_payload());
    assert_eq!(tail[1]["kind"], "delivery");
    assert_eq!(tail[1]["key"], effect_key());
    assert_eq!(tail[1]["answers"], tail[0]["seq"]);
    assert_eq!(
        tail[1]["payload"]["sets"],
        json!([{"key": [{"name": RUN}, {"name": "$state", "id": "effects"}], "value": 1}])
    );
    assert_eq!(tail[2]["kind"], "settle");
    assert_eq!(tail[2]["key"], json!([{"name": RUN}, {"name": "$settle"}]));
    let value = json!({"sum": KILLS * (KILLS + 1) / 2, "effects": 1});
    assert_eq!(
        *report,
        json!({"layout": value, "settled": {"status": "done", "output": value},
        "callbacks": 1, "evaluations": evaluations, "issues": [], "storeErrors": []})
    );
    assert_eq!(tail[2]["payload"], report["settled"]);
    entries
}

async fn campaign() {
    let modules = modules();
    let (scratch, graph, elapsed, runtime) = setup().await;
    let mut lease = claim(&graph, "campaign-initial").await;
    let mut worker = Worker::start(&scratch.0, Scenario::Baseline, false);
    running(&runtime).await;
    ready(&runtime, &lease).await;
    assert!(
        renderer(&modules, &runtime, &lease, 0, Mode::Arm)
            .await
            .is_none()
    );

    let start = Instant::now();
    let mut random = SEED;
    let mut completed_at_cut = 0;
    for index in 0..KILLS {
        let before = durable_projection(&runtime).await.entries().to_vec();
        let next = 1 + check_prefix(&before);
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let delay = Duration::from_millis(random % 81);
        assert!(
            renderer(
                &modules,
                &runtime,
                &lease,
                next,
                Mode::Kill {
                    worker: Some(worker),
                    delay,
                },
            )
            .await
            .is_none()
        );
        let after = durable_projection(&runtime).await;
        assert!(
            after.entries().starts_with(&before),
            "checkpoint prefix changed after SIGKILL #{index}: seed={SEED:#x}, delay={delay:?}"
        );
        let added = check_prefix(after.entries()) + 1 - next;
        assert!(added <= 1);
        completed_at_cut += added;
        assert_eq!(
            runtime.status(RUN).await.expect("status after SIGKILL"),
            Some(RunStatus::Pending)
        );
        elapsed.fetch_add(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
        let next_lease = claim(&graph, &format!("campaign-recovery-{index}")).await;
        assert_eq!(next_lease.epoch, lease.epoch + 1);
        lease = next_lease;
        worker = Worker::start(&scratch.0, Scenario::Recover, false);
        ready(&runtime, &lease).await;
        assert_eq!(
            durable_projection(&runtime).await.entries(),
            after.entries(),
            "retired lease appended queued work after reclaim at SIGKILL #{index}"
        );
    }
    eprintln!(
        "renderer worker kill seed={SEED:#x} verified_kills={KILLS} committed_at_cut={completed_at_cut} interrupted_at_cut={} elapsed={:?}",
        KILLS - completed_at_cut,
        start.elapsed()
    );
    let (recovered, journal) = finish(&modules, &runtime, &lease, worker).await;

    let reader = Durare::sqlite(&scratch.0.join("bead.sqlite"))
        .await
        .expect("reopen for native replay");
    let checkpoint = reader
        .steps(RUN)
        .await
        .expect("capture terminal journal steps");
    let replay = renderer(&modules, &reader, &lease, KILLS, Mode::Replay)
        .await
        .expect("fold-only renderer report");
    assert_eq!(replay["layout"], recovered["layout"]);
    assert_eq!(replay["settled"], recovered["settled"]);
    for key in ["issues", "storeErrors"] {
        assert_eq!(replay[key], json!([]));
    }
    assert_eq!(replay["callbacks"], 0);
    assert_eq!(replay["evaluations"], 0);
    assert_eq!(
        reader.steps(RUN).await.expect("steps after replay"),
        checkpoint
    );

    let (baseline, graph, _, runtime) = setup().await;
    let lease = claim(&graph, "campaign-uninterrupted").await;
    let worker = Worker::start(&baseline.0, Scenario::Baseline, false);
    running(&runtime).await;
    ready(&runtime, &lease).await;
    let uninterrupted = renderer(&modules, &runtime, &lease, KILLS, Mode::Baseline)
        .await
        .expect("the uninterrupted renderer commits its own proposal and final layout");
    let baseline_journal = assert_terminal(&runtime, worker, &uninterrupted, KILLS).await;
    assert_eq!(recovered["layout"], uninterrupted["layout"]);
    assert_eq!(recovered["settled"], uninterrupted["settled"]);
    let without_epoch = |entries: Vec<Value>| -> Vec<Value> {
        entries
            .into_iter()
            .map(|mut entry| {
                entry
                    .as_object_mut()
                    .expect("journal entry")
                    .remove("epoch");
                entry
            })
            .collect()
    };
    assert_eq!(without_epoch(journal), without_epoch(baseline_journal));
}

#[tokio::test]
async fn a_hundred_seeded_worker_kills_preserve_a_renderer_journal_and_layout() {
    tokio::time::timeout(LIMIT, campaign())
        .await
        .expect("native renderer SIGKILL campaign exceeded four minutes");
}
