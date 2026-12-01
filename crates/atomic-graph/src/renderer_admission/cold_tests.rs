// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::{
    sqlite::SqliteStore,
    store::{Actor, Draft, GraphStore},
};
use atomic_durable::{
    Durare, StepRecord,
    usage::{Admission, Caps, Charge, Scope},
};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RUN: &str = "bead";
const TTL: Duration = Duration::from_secs(30);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn turn_key(number: u32, attempt: Option<u32>) -> Value {
    let mut leaf = json!({"name": "$turn", "id": number.to_string()});
    if let Some(attempt) = attempt {
        leaf["attempt"] = json!(attempt);
    }
    json!([{"name":RUN},{"name":"agent"},leaf])
}

fn input_entry(params: &Value) -> Value {
    let mut key = params["key"].clone();
    key[2]["name"] = json!("$input");
    json!({"key": key, "kind":"read", "payload":{"value":{"input":params["input"],"after":params["after"]}}})
}

fn authority(lease: &Lease, entries: &[Value], params: &Value) -> TurnAuthority {
    let records = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let mut entry = entry.clone();
            entry["journal"] = json!(RUN);
            entry["seq"] = json!(index + 1);
            json!({"entry": entry, "existing": false})
        })
        .collect::<Vec<_>>();
    let projection = Projection::from_steps(
        RUN,
        &[StepRecord {
            step_id: 0,
            name: "append".into(),
            child_workflow_id: None,
            output: Some(json!({"entries": records})),
            error: None,
            started_at: None,
            completed_at: None,
        }],
        "append",
    )
    .expect("durable renderer projection");
    let mut params = params.clone();
    params["epoch"] = json!(lease.epoch);
    TurnAuthority::new(lease.clone(), RUN.into(), projection, params).expect("bind scoped turn")
}

fn budget() -> Request {
    Request {
        id: String::new(),
        run: RUN.into(),
        model: "fixture".into(),
        chain: vec![Scope::run(
            RUN,
            Caps {
                tokens: 100,
                millis: 10_000,
                micro_usd: Some(100),
            },
        )],
        reserve: Charge {
            tokens: 20,
            millis: 100,
            micro_usd: 3,
        },
        maximum: Charge {
            tokens: 20,
            millis: 100,
            micro_usd: 3,
        },
        turn: false,
        longest: None,
    }
}

async fn claim(graph: &SqliteStore, name: &str) -> Lease {
    graph
        .claim(Actor::agent(name), name.into(), RUN.into(), TTL)
        .await
        .expect("claim succeeds")
        .expect("bead available")
}

async fn advance(runtime: &Durare, lease: &Lease, before: u64, after: u64) {
    let lease = lease.clone();
    runtime
        .control_transaction(move |mut tx| {
            let lease = lease.clone();
            Box::pin(async move { advance_journal_head(&mut tx, &lease, RUN, before, after).await })
        })
        .await
        .expect("commit graph journal fence");
}

#[tokio::test]
async fn sealed_interruption_survives_a_holder_loss_before_append_and_authorizes_one_exact_retry() {
    for observe_first in [false, true] {
        let start = SystemTime::now();
        let nonce = start
            .duration_since(UNIX_EPOCH)
            .expect("time after epoch")
            .as_nanos();
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "atomic-interrupt-seal-{}-{nonce}-{observe_first}",
            std::process::id()
        )));
        fs::create_dir(&scratch.0).expect("create scratch");
        let database = scratch.0.join("bead.sqlite");
        let elapsed = Arc::new(AtomicU64::new(0));
        let clock = elapsed.clone();
        let graph = SqliteStore::open(&database, move || {
            start + Duration::from_secs(clock.load(Ordering::Relaxed))
        })
        .expect("open graph");
        graph
            .create_item(
                Actor::agent("fixture"),
                "create".into(),
                Draft::new(RUN, "cold test"),
            )
            .await
            .expect("create a bead");
        let runtime = Durare::sqlite(&database).await.expect("open ledger");
        let original = claim(&graph, "old").await;
        let agent = json!({"model":"fixture","instructions":"trusted prompt"});
        let anchor = json!({"threadId":"original-thread","turnId":"completed-turn","commit":"anchor-commit"});
        let params = json!({"journal":RUN,"key":turn_key(2,None),"agent":agent,"input":"frozen input","after":anchor});
        let mut entries = vec![
            json!({"key":[{"name": RUN},{"name":"agent"},{"name":"$thread"}], "kind":"read", "payload":{"value":agent}}),
            json!({"key":turn_key(1,None),"kind":"turn","payload":{"status":"completed","threadId":anchor["threadId"],"turnId":anchor["turnId"],"commit":anchor["commit"]}}),
            input_entry(&params),
        ];
        advance(&runtime, &original, 0, 3).await;
        let first = authority(&original, &entries, &params);
        let GuardedAdmission::Ledger(Admission::Admitted {
            request, attempt, ..
        }) = first
            .clone()
            .admit(&runtime.ledger(), budget())
            .await
            .expect("reserve prior turn")
        else {
            panic!("first turn needs an active reservation");
        };
        let observation = ObservedTurn {
            attempt,
            thread_id: "interrupted-thread".into(),
            input_id: "interrupted-input".into(),
            turn_id: "interrupted-turn".into(),
        };
        assert_eq!(
            first
                .begin_dispatch(
                    &runtime,
                    &request,
                    attempt,
                    &observation.thread_id,
                    &observation.input_id,
                    false
                )
                .await
                .expect("original dispatch"),
            None
        );
        assert!(
            first
                .seal_interruption(&runtime, &original, &observation)
                .await
                .expect("cannot seal own live claim")
                .is_none()
        );
        if observe_first {
            assert!(
                first
                    .record_observed_turn(&runtime, &request, &observation)
                    .await
                    .expect("confirm hosted observation")
            );
        }

        elapsed.store(TTL.as_secs() + 1, Ordering::Relaxed);
        let replacement = claim(&graph, "after-death").await;
        let new = authority(&replacement, &entries, &params);
        assert!(first.interrupted_entry(&runtime).await.is_err());
        assert!(
            new.interrupted_entry(&runtime)
                .await
                .expect("no proof yet")
                .is_none()
        );
        assert!(
            !new.release_undispatched(&runtime, &request, attempt)
                .await
                .expect("could have sent")
        );
        let mut wrong = observation.clone();
        wrong.input_id = "wrong-input".into();
        assert!(
            new.seal_interruption(&runtime, &original, &wrong)
                .await
                .expect("wrong observation is refused")
                .is_none()
        );
        let mut forged = params.clone();
        forged["key"] = turn_key(2, Some(1));
        let phantom = new
            .interruption_entry_for(&params["key"], &observation, (0, 0))
            .expect("shape carried by an untrusted journal entry");
        let mut forged_entries = entries.clone();
        forged_entries.extend([phantom, input_entry(&forged)]);
        let forged = authority(&replacement, &forged_entries, &forged);
        assert!(
            runtime
                .control_transaction(move |mut tx| {
                    let forged = forged.clone();
                    Box::pin(async move { forged.validate_interrupted_retry(&mut tx).await })
                })
                .await
                .is_err(),
            "an interrupted entry alone cannot authorize a retry"
        );
        let mut shifted = params.clone();
        shifted["after"]["commit"] = json!("wrong-anchor");
        assert!(
            authority(&replacement, &entries, &shifted)
                .seal_interruption(&runtime, &original, &observation)
                .await
                .is_err()
        );
        let sealed = new
            .seal_interruption(&runtime, &original, &observation)
            .await
            .expect("seal reaped attempt")
            .expect("canonical interrupted entry");
        assert_eq!(
            new.seal_interruption(&runtime, &original, &observation)
                .await
                .expect("repeat the seal"),
            Some(sealed.clone())
        );
        assert_eq!(
            new.clone()
                .admit(&runtime.ledger(), budget())
                .await
                .expect("do not redispatch original logical attempt"),
            GuardedAdmission::Declined(TurnDecline::Existing)
        );
        let old_charge = runtime
            .ledger()
            .attempts(RUN)
            .await
            .expect("old charge after the seal")
            .remove(0);
        assert_eq!(old_charge.state, "settled");
        assert_eq!(old_charge.charged.tokens, 20);
        assert_eq!(old_charge.charged.micro_usd, 3);
        assert!(
            !new.release_undispatched(&runtime, &request, attempt)
                .await
                .expect("sealed was not unused")
        );

        // The holder that sealed the dispatch disappears before writing to the journal.
        drop(runtime);
        elapsed.store(2 * (TTL.as_secs() + 1), Ordering::Relaxed);
        let recovering = claim(&graph, "after-seal-loss").await;
        let runtime = Durare::sqlite(&database)
            .await
            .expect("reopen work after seal loss");
        let missing_entry = authority(&recovering, &entries, &params);
        assert_eq!(
            missing_entry
                .interrupted_entry(&runtime)
                .await
                .expect("recover interrupted append from the seal"),
            Some(sealed.clone())
        );
        entries.push(sealed);
        let mut retry = params.clone();
        retry["key"] = turn_key(2, Some(1));
        entries.push(input_entry(&retry));
        advance(&runtime, &recovering, 3, 5).await;
        let mut changed = retry.clone();
        changed["input"] = json!("substituted retry input");
        let mut changed_entries = entries.clone();
        changed_entries[4] = input_entry(&changed);
        assert!(
            authority(&recovering, &changed_entries, &changed)
                .admit(&runtime.ledger(), budget())
                .await
                .is_err()
        );
        let retry = authority(&recovering, &entries, &retry);
        let GuardedAdmission::Ledger(Admission::Admitted {
            request: next,
            attempt: next_attempt,
            ..
        }) = retry
            .clone()
            .admit(&runtime.ledger(), budget())
            .await
            .expect("admit exact retry")
        else {
            panic!("the exact next attempt should reserve once");
        };
        assert_ne!(request, next);
        assert_eq!(
            retry
                .clone()
                .admit(&runtime.ledger(), budget())
                .await
                .expect("no duplicate retry"),
            GuardedAdmission::Declined(TurnDecline::Existing)
        );
        assert_eq!(
            retry
                .begin_dispatch(
                    &runtime,
                    &next,
                    next_attempt,
                    "clean-fork",
                    "new-input",
                    false
                )
                .await
                .expect("dispatch exact retry"),
            None
        );
        assert!(
            retry
                .begin_dispatch(
                    &runtime,
                    &next,
                    next_attempt,
                    "clean-fork",
                    "new-input",
                    false
                )
                .await
                .is_err()
        );
        let attempts = runtime
            .ledger()
            .attempts(RUN)
            .await
            .expect("original and retry charges");
        assert_eq!(attempts.len(), 2);
        assert!(attempts.contains(&old_charge));
        assert!(
            attempts
                .iter()
                .any(|row| row.request == next && row.state == "reserved")
        );
    }
}
