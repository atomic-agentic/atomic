// SPDX-License-Identifier: Apache-2.0

use super::{
    DurableRuntime, Durare, LEASE_TTL, Lease, Ordering, RUN, RecoveryCut, Request, RunStatus,
    Scenario, Value, Worker, assert_worker_finished, claim, durable_projection, json, render,
    report, running, send, setup,
};

pub(super) const ENTRY: &str = "atomic-renderer:///scope-retirement-recovery.mjs";

fn scope_key(explicit: bool, recovering: bool, leaf: &str) -> Value {
    let mut scope = json!({"name": "triage"});
    if explicit {
        scope["attempt"] = json!(if recovering { 2 } else { 1 });
    }
    json!([{"name": RUN}, scope, {"name": leaf}])
}

pub(super) fn is_retirement(entry: &Value) -> bool {
    entry["kind"] == "admission"
        && entry["payload"] == json!({"retired": true})
        && [
            scope_key(false, false, "$retired"),
            scope_key(true, false, "$retired"),
        ]
        .contains(&entry["key"])
}

pub(super) async fn answer_effect(
    runtime: &Durare,
    lease: &Lease,
    call: &Value,
    explicit: bool,
    recovering: bool,
) -> Value {
    assert!(
        !recovering || explicit,
        "a refused retry attempted an effect"
    );
    let params = &call["params"];
    let key = scope_key(explicit, recovering, "send");
    assert_eq!(params["key"], key);
    assert_eq!(params["journal"], RUN);
    assert_eq!(params["epoch"], lease.epoch);
    let value = if recovering { "second" } else { "first" };
    let projection = durable_projection(runtime).await;
    let recorded = projection
        .entries()
        .iter()
        .any(|entry| entry["kind"] == "outcome" && entry["key"] == key);
    if call["method"] == "hold" {
        assert!(recorded, "release only the already applied fake effect");
        assert_eq!(params["held"], true);
        return json!({"stage": "done"});
    }
    assert_eq!(call["method"], "propose");
    assert_eq!(
        params["tool"],
        json!({"name": "sink", "binding": "retirement-fixture"})
    );
    assert_eq!(params["input"], value);
    assert!(!recorded, "do not repeat an applied fake effect");
    // The fake sink supplies one outcome per admitted request. Store it in
    // the same fenced Durare journal used by the renderer's own appends.
    let receipt = format!("scope-retry:{value}");
    let reply = send(
        runtime,
        Request::append(
            receipt.clone(),
            lease.clone(),
            vec![json!({
                "key": key, "kind": "outcome", "payload": {
                    "status": "done", "outcomeId": receipt, "value": value,
                },
            })],
        ),
    )
    .await;
    let entries = reply.entries.expect("current lease records the outcome");
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].existing);
    json!({"status": "new", "stage": "done", "operationId": receipt})
}

#[tokio::test]
async fn a_replacement_renderer_cannot_reuse_a_retired_scope_without_a_new_attempt() {
    for explicit in [false, true] {
        let (scratch, graph, elapsed, runtime) = setup().await;
        let old = claim(&graph, "before-retirement-crash").await;
        let cut = RecoveryCut::ScopeRetirement;
        let first = Worker::with_failpoint(&scratch.0, Scenario::Baseline, Some(cut.checkpoint()));
        running(&runtime).await;
        let interrupted = render(
            runtime.clone(),
            old.clone(),
            Scenario::ScopeRetry {
                explicit,
                recovering: false,
            },
            Some((first, cut)),
        )
        .await;
        assert_eq!(
            interrupted
                .calls
                .iter()
                .filter(|call| call["method"] == "propose")
                .count(),
            1,
            "the original scope proposes exactly once"
        );
        let interrupted = report(interrupted);
        assert!(interrupted["settled"].is_null(), "{interrupted}");
        assert_eq!(
            interrupted["issues"],
            json!([{
                "kind": "failed", "method": "append", "key": scope_key(explicit, false, "$retired"),
                "code": "unavailable", "message": "Durare worker died before acknowledgement",
            }]),
            "{interrupted}"
        );
        assert_eq!(
            runtime.status(RUN).await.expect("interrupted status"),
            Some(RunStatus::Pending)
        );
        let checkpoint = durable_projection(&runtime).await;
        let [outcome, settlement, delivery, retired] = checkpoint.entries() else {
            panic!("unexpected durable prefix: {:?}", checkpoint.entries());
        };
        assert_eq!(outcome["kind"], "outcome");
        assert_eq!(outcome["key"], scope_key(explicit, false, "send"));
        assert_eq!(outcome["payload"]["value"], "first");
        assert_eq!(settlement["kind"], "settle");
        assert_eq!(settlement["key"], scope_key(explicit, false, "$settle"));
        assert_eq!(delivery["kind"], "delivery");
        assert_eq!(delivery["answers"], settlement["seq"]);
        assert_eq!(
            delivery["payload"]["sets"],
            json!([{"key": [{"name": RUN}, {"name": "$state", "id": "first-finished"}], "value": true}])
        );
        assert!(cut.matches(retired), "{retired}");
        assert_eq!(retired["key"], scope_key(explicit, false, "$retired"));
        assert_eq!(retired["epoch"], old.epoch);

        elapsed.store(LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
        let new = claim(&graph, "after-retirement-crash").await;
        assert!(new.epoch > old.epoch);
        let second = Worker::start(&scratch.0, Scenario::Recover, false);
        let resumed = render(
            runtime.clone(),
            new.clone(),
            Scenario::ScopeRetry {
                explicit,
                recovering: true,
            },
            None,
        )
        .await;
        assert_worker_finished(second.output().await);
        assert!(
            !resumed.calls.iter().any(|call| call["method"] == "turn"),
            "unexpected Codex turn: {:?}",
            resumed.calls
        );
        assert_eq!(
            resumed
                .calls
                .iter()
                .filter(|call| call["method"] == "propose")
                .count(),
            usize::from(explicit),
            "only the explicit new attempt can propose after reclaim"
        );
        let resumed = report(resumed);
        for field in ["errors", "issues", "storeErrors"] {
            assert_eq!(resumed[field], json!([]), "{resumed}");
        }
        let result =
            json!({"status": "done", "output": if explicit { "second" } else { "refused" }});
        assert_eq!(resumed["settled"], result, "{resumed}");
        let finished = durable_projection(&runtime).await;
        assert!(finished.entries().starts_with(checkpoint.entries()));
        let tail = &finished.entries()[checkpoint.entries().len()..];
        assert!(tail.iter().all(|entry| entry["epoch"] == new.epoch));
        if explicit {
            let [outcome, settlement, _root] = tail else {
                panic!("unexpected explicit retry tail: {tail:?}");
            };
            assert_eq!(outcome["kind"], "outcome");
            assert_eq!(outcome["key"], scope_key(true, true, "send"));
            assert_eq!(outcome["payload"]["value"], "second");
            assert_eq!(settlement["kind"], "settle");
            assert_eq!(settlement["key"], scope_key(true, true, "$settle"));
            assert_eq!(settlement["payload"], result);
        } else {
            let [error, _root] = tail else {
                panic!("unexpected refused retry tail: {tail:?}");
            };
            assert_eq!(error["kind"], "error");
            assert_eq!(error["key"], json!([{"name": RUN}, {"name": "$error"}]));
            assert_eq!(
                error["payload"],
                json!({
                    "name": "DuplicateKey",
                    "message": "the scope renderer-recovery/triage already finished and left the tree; a retry needs a new attempt",
                })
            );
        }
        let root = tail.last().expect("terminal root settlement");
        assert_eq!(root["key"], json!([{"name": RUN}, {"name": "$settle"}]));
        assert_eq!(root["kind"], "settle");
        assert_eq!(root["payload"], result);
        assert_eq!(
            runtime.status(RUN).await.expect("replacement status"),
            Some(RunStatus::Succeeded)
        );
    }
}
