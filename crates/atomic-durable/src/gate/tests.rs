// SPDX-License-Identifier: Apache-2.0

//! The gate store and durable gates, written against [`DurableRuntime`]
//! alone and run on SQLite and (with `postgres-tests`) PostgreSQL:
//!
//! - a gate is opened, listed and decided with no work graph, and the
//!   decision completes the workflow's wait;
//! - a replayed decision returns the original result; a different decision
//!   on a decided gate gets a typed conflict carrying the winner; a command
//!   id reused for another decision is refused;
//! - only an approver, deciding on the proposal the gate shows, decides it;
//! - only the credential a principal enrolled decides for it;
//! - a wake-up the store does not back passes nothing;
//! - a deadline that passes expires the gate, which authorizes nothing, and
//!   a later decision gets the expiry as its conflict;
//! - changed content cannot reuse an earlier approval;
//! - a run forked from, or imported as, an approved run does not pass its
//!   gate on the copied checkpoints: the store has no approval for it, and
//!   an approval copied in from another run names that run.

use super::*;
use crate::runtime::{Durare, RunStatus};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

fn unique(tag: &str) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{tag}_{}_{n}_{nanos}", std::process::id())
}

async fn sqlite() -> Durare {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_gates")));
    Durare::sqlite(&path).await.expect("sqlite engine")
}

/// An engine on a schema of its own, which the returned guard drops.
#[cfg(feature = "postgres-tests")]
async fn postgres() -> (Durare, crate::testing::TestSchema) {
    let schema = crate::testing::schema("gates").await;
    let rt = Durare::postgres(schema.url(), schema.name())
        .await
        .expect("postgres engine");
    (rt, schema)
}

/// Each backend's engine, and what must outlive it.
mod backends {
    use super::Durare;

    pub(super) async fn sqlite() -> (Durare, ()) {
        (super::sqlite().await, ())
    }

    #[cfg(feature = "postgres-tests")]
    pub(super) async fn postgres() -> (Durare, crate::testing::TestSchema) {
        super::postgres().await
    }
}

fn operator() -> Principal {
    Principal::local("dev")
}

/// The operator's credential, enrolled.
async fn me<R: DurableRuntime>(rt: &R) -> HumanCredential {
    let credential = HumanCredential::new(operator(), "the operator's secret");
    enroll(rt, &credential).await.expect("enroll");
    credential
}

const EVIDENCE: &str = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

/// The input of the test workflow: what its gate shows, the evidence it
/// lists, and how long it waits.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Gated {
    show: Value,
    evidence: Vec<String>,
    timeout_ms: Option<u64>,
}

fn spec(input: &Gated) -> GateSpec {
    GateSpec {
        workflow: "gated".into(),
        title: "Accept the reviewed summary".into(),
        show: input.show.clone(),
        evidence: input.evidence.clone(),
        approvers: resolve(
            "accept",
            None,
            &Deployment::Local {
                operator: operator(),
            },
        )
        .expect("approvers"),
        tier: Tier::High,
        timeout: input.timeout_ms.map(Duration::from_millis),
        on_timeout: OnTimeout::Reject,
        question: None,
    }
}

fn register<R: DurableRuntime>(rt: &mut R) {
    rt.register("gated", |ctx: R::Context, input: Gated| async move {
        gate(&ctx, "accept", spec(&input)).await
    });
}

fn input(timeout_ms: Option<u64>) -> Gated {
    Gated {
        show: json!({"draft": "Two units cost 2.50.", "review": "approve"}),
        evidence: vec![EVIDENCE.into()],
        timeout_ms,
    }
}

/// Start the test workflow and wait until its gate is in the store.
async fn start_gated<R: DurableRuntime>(rt: &R, input: Gated) -> (String, Gate) {
    let run = unique("gated");
    rt.start("gated", &run, input).await.expect("start");
    let id = gate_id(&run, "accept");
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(g) = find(rt, &id).await.expect("find") {
            return (run, g);
        }
        assert!(Instant::now() < until, "gate {id} never opened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The run's result, failing the test instead of waiting forever when a
/// run that should finish keeps waiting.
async fn outcome<R: DurableRuntime>(rt: &R, run: &str) -> Result<Resolution> {
    tokio::time::timeout(Duration::from_secs(30), rt.result::<Resolution>(run))
        .await
        .unwrap_or_else(|_| panic!("{run} is still waiting at its gate"))
}

fn command(gate: &Gate, id: &str, verdict: Verdict) -> DecisionCommand {
    DecisionCommand {
        command_id: id.into(),
        gate: gate.id.clone(),
        verdict,
        comment: Some("looks right".into()),
        proposal: gate.proposal.clone(),
        answer: None,
    }
}

async fn a_gate_is_opened_listed_and_decided<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;

    assert_eq!(opened.id, format!("{run}:accept"));
    assert_eq!(opened.run, run);
    assert_eq!(opened.workflow, "gated");
    assert_eq!(opened.step, "accept");
    assert_eq!(opened.title, "Accept the reviewed summary");
    assert_eq!(opened.show, input(None).show);
    assert_eq!(opened.evidence, [EVIDENCE]);
    assert_eq!(
        opened.proposal,
        proposal_digest(&opened.title, &opened.show, &opened.evidence)
    );
    assert_eq!(opened.approvers, [operator()]);
    assert_eq!(opened.tier, Tier::High);
    assert_eq!(opened.deadline, None);
    assert_eq!(opened.resolution, None);
    let open = gates(
        &rt,
        GateFilter {
            open_only: true,
            run: Some(run.clone()),
        },
    )
    .await
    .expect("list");
    assert_eq!(open, std::slice::from_ref(&opened));

    let decision = decide(
        &rt,
        &me(&rt).await,
        command(&opened, "c1", Verdict::Approve),
    )
    .await
    .expect("decided");
    assert_eq!(decision.verdict, Verdict::Approve);
    assert_eq!(decision.by, operator());
    assert_eq!(decision.comment.as_deref(), Some("looks right"));
    assert_eq!(decision.command, "c1");

    let resolution: Resolution = outcome(&rt, &run).await.expect("the run passes the gate");
    assert_eq!(resolution, Resolution::Decided(decision.clone()));
    assert!(resolution.approved());
    let stored = find(&rt, &opened.id).await.expect("find").expect("stored");
    assert_eq!(stored.resolution, Some(Resolution::Decided(decision)));
    assert!(
        gates(
            &rt,
            GateFilter {
                open_only: true,
                run: Some(run.clone())
            }
        )
        .await
        .expect("list")
        .is_empty()
    );
    let names: Vec<String> = rt
        .steps(&run)
        .await
        .expect("steps")
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names.first().map(String::as_str), Some("accept.gate"));
    assert_eq!(names.last().map(String::as_str), Some("accept.decision"));
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn a_replayed_decision_returns_the_original_and_another_conflicts<R: DurableRuntime>(
    mut rt: R,
) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;

    let first = decide(
        &rt,
        &me(&rt).await,
        command(&opened, "c1", Verdict::Approve),
    )
    .await
    .expect("decided");
    let replay = decide(
        &rt,
        &me(&rt).await,
        command(&opened, "c1", Verdict::Approve),
    )
    .await;
    assert_eq!(replay, Ok(first.clone()), "a replay returns the original");

    let winning = Resolution::Decided(first.clone());
    let other = decide(&rt, &me(&rt).await, command(&opened, "c2", Verdict::Reject)).await;
    assert_eq!(
        other,
        Err(DecideError::Conflict {
            gate: opened.id.clone(),
            winning: winning.clone()
        }),
        "a different decision gets the winner"
    );
    let other_again = decide(&rt, &me(&rt).await, command(&opened, "c2", Verdict::Reject)).await;
    assert_eq!(other_again, other, "and so does its replay");

    let reused = decide(&rt, &me(&rt).await, command(&opened, "c1", Verdict::Reject)).await;
    assert_eq!(reused, Err(DecideError::CommandReused("c1".into())));

    assert_eq!(outcome(&rt, &run).await, Ok(winning.clone()));
    let stored = find(&rt, &opened.id).await.expect("find").expect("stored");
    assert_eq!(
        stored.resolution,
        Some(winning),
        "the first decision stands"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn only_an_approver_on_the_shown_proposal_decides<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;

    let stranger = Principal::local("someone-else");
    let theirs = HumanCredential::new(stranger.clone(), "their own secret");
    enroll(&rt, &theirs).await.expect("enroll");
    assert_eq!(
        decide(&rt, &theirs, command(&opened, "c1", Verdict::Approve)).await,
        Err(DecideError::NotAnApprover {
            gate: opened.id.clone(),
            who: stranger
        })
    );
    let mut stale = command(&opened, "c2", Verdict::Approve);
    stale.proposal = proposal_digest("Accept the reviewed summary", &json!({"draft": "old"}), &[]);
    assert_eq!(
        decide(&rt, &me(&rt).await, stale.clone()).await,
        Err(DecideError::ProposalChanged {
            gate: opened.id.clone(),
            shown: stale.proposal.clone(),
            current: opened.proposal.clone(),
        })
    );
    let mut missing = command(&opened, "c3", Verdict::Approve);
    missing.gate = format!("{run}:nowhere");
    assert_eq!(
        decide(&rt, &me(&rt).await, missing.clone()).await,
        Err(DecideError::NoSuchGate(missing.gate))
    );
    let still = find(&rt, &opened.id).await.expect("find").expect("stored");
    assert_eq!(still.resolution, None, "none of those decided anything");

    // The refused commands recorded nothing, so their ids are still free.
    let decision = decide(&rt, &me(&rt).await, command(&opened, "c1", Verdict::Reject))
        .await
        .expect("decided");
    let resolution: Resolution = outcome(&rt, &run).await.expect("finishes");
    assert_eq!(resolution, Resolution::Decided(decision));
    assert!(!resolution.approved(), "a rejection does not pass the gate");
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// Wait until `run` has recorded at least `n` operations.
/// A decision counts only with the credential its principal enrolled: one
/// with no credential enrolled, or with a guessed one, records nothing, and
/// enrolling again cannot replace the first credential.
async fn only_the_enrolled_credential_decides<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;

    let claimed = HumanCredential::new(operator(), "a guess");
    assert!(!enrolled(&rt, &operator()).await.expect("enrolled"));
    assert_eq!(
        decide(&rt, &claimed, command(&opened, "c1", Verdict::Approve)).await,
        Err(DecideError::NotEnrolled(operator()))
    );
    let mine = me(&rt).await;
    assert!(enrolled(&rt, &operator()).await.expect("enrolled"));
    assert_eq!(
        enroll(&rt, &mine).await.expect("again"),
        Enrollment::AlreadyEnrolled
    );
    assert!(matches!(
        enroll(&rt, &claimed).await,
        Err(EnrollError::Different(p)) if p == operator()
    ));
    assert_eq!(
        decide(&rt, &claimed, command(&opened, "c1", Verdict::Approve)).await,
        Err(DecideError::BadCredential(operator()))
    );
    let still = find(&rt, &opened.id).await.expect("find").expect("stored");
    assert_eq!(still.resolution, None, "neither decided anything");

    // Rotating replaces the credential: the old one no longer decides.
    let rotated = HumanCredential::new(operator(), "the rotated secret");
    assert_eq!(
        replace_enrollment(&rt, &rotated).await.expect("rotate"),
        Enrollment::Replaced
    );
    assert_eq!(
        replace_enrollment(&rt, &rotated).await.expect("again"),
        Enrollment::AlreadyEnrolled
    );
    assert_eq!(
        decide(&rt, &mine, command(&opened, "c1", Verdict::Approve)).await,
        Err(DecideError::BadCredential(operator()))
    );
    replace_enrollment(&rt, &mine).await.expect("back");

    // The refused commands recorded nothing, so their id is still free.
    let decision = decide(&rt, &mine, command(&opened, "c1", Verdict::Approve))
        .await
        .expect("decided");
    assert_eq!(decision.by, operator());
    assert!(outcome(&rt, &run).await.expect("finishes").approved());
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// Only the credential a principal enrolled authenticates it, for a
/// human-only action that decides nothing: none enrolled, a guess, and an
/// old credential after rotation are each refused, naming why.
async fn only_the_enrolled_credential_authenticates<R: DurableRuntime>(rt: R) {
    let guess = HumanCredential::new(operator(), "a guess");
    assert_eq!(
        authenticate(&rt, &guess).await,
        Err(DecideError::NotEnrolled(operator()))
    );
    let mine = me(&rt).await;
    assert_eq!(authenticate(&rt, &mine).await, Ok(()));
    assert_eq!(
        authenticate(&rt, &guess).await,
        Err(DecideError::BadCredential(operator()))
    );
    let rotated = HumanCredential::new(operator(), "the rotated secret");
    replace_enrollment(&rt, &rotated).await.expect("rotate");
    assert_eq!(
        authenticate(&rt, &mine).await,
        Err(DecideError::BadCredential(operator()))
    );
    assert_eq!(authenticate(&rt, &rotated).await, Ok(()));
    let other = HumanCredential::new(Principal::local("eve"), "the operator's secret");
    assert_eq!(
        authenticate(&rt, &other).await,
        Err(DecideError::NotEnrolled(Principal::local("eve")))
    );
}

/// A question gate takes only an answer that fits its question, records
/// it as the decision, and, asked to remember, keeps it in the feedback
/// log; an approval gate takes no answer.
async fn a_question_gate_takes_only_an_answer_that_fits<R: DurableRuntime>(mut rt: R) {
    rt.register("asked", |ctx: R::Context, remember: bool| async move {
        let mut s = spec(&input(None));
        s.workflow = "asked".into();
        s.title = "Which channel?".into();
        s.question = Some(Question {
            answer: json!({"enum": ["stable", "beta"]}),
            remember,
            default: None,
        });
        gate(&ctx, "pick", s).await
    });
    register(&mut rt);
    rt.launch().await.expect("launch");
    let me = me(&rt).await;
    let mut results = Vec::new();
    for remember in [true, false] {
        let run = unique("asked");
        rt.start("asked", &run, remember).await.expect("start");
        let id = gate_id(&run, "pick");
        let opened = loop {
            if let Some(g) = find(&rt, &id).await.expect("find") {
                break g;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(opened.question.as_ref().map(|q| q.remember), Some(remember));
        let answering = |id: &str, answer: Option<Value>| DecisionCommand {
            answer,
            ..command(&opened, &format!("{run}-{id}"), Verdict::Approve)
        };
        for (cmd, why) in [
            (
                answering("c1", Some(json!("nightly"))),
                "does not answer it",
            ),
            (answering("c2", None), "answer it"),
            (
                DecisionCommand {
                    answer: Some(json!("beta")),
                    ..command(&opened, &format!("{run}-c3"), Verdict::Reject)
                },
                "a rejection gives no answer",
            ),
        ] {
            match decide(&rt, &me, cmd).await {
                Err(DecideError::BadAnswer { why: got, .. }) => {
                    assert!(got.contains(why), "{got}")
                }
                other => panic!("{other:?}"),
            }
        }
        let decision = decide(&rt, &me, answering("c4", Some(json!("beta"))))
            .await
            .expect("answered");
        assert_eq!(decision.answer, Some(json!("beta")));
        let resolution = outcome(&rt, &run).await.expect("finishes");
        assert_eq!(resolution, Resolution::Decided(decision.clone()));
        results.push((id, remember));
    }
    let log = feedback(&rt).await.expect("feedback");
    assert_eq!(
        log.len(),
        1,
        "only the gate that asked to remember: {log:?}"
    );
    assert_eq!(log[0].gate, results[0].0);
    assert_eq!(log[0].ask, "Which channel?");
    assert_eq!(log[0].answer, json!("beta"));
    assert_eq!(log[0].by, Some(operator()));

    // An approval gate takes no answer.
    let (_, plain) = start_gated(&rt, input(None)).await;
    let cmd = DecisionCommand {
        answer: Some(json!("beta")),
        ..command(&plain, "c5", Verdict::Approve)
    };
    assert!(matches!(
        decide(&rt, &me, cmd).await,
        Err(DecideError::BadAnswer { .. })
    ));
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// Silence selects a question's default when its deadline passes: the store
/// records the gate as resolved with that answer, remembers it when asked
/// to (by no one), and a decision after it gets the default as its
/// conflict. A null default is a default.
async fn silence_selects_a_questions_default<R: DurableRuntime>(mut rt: R) {
    rt.register("silent", |ctx: R::Context, default: Value| async move {
        let mut s = spec(&input(Some(300)));
        s.workflow = "silent".into();
        s.title = "Which channel?".into();
        s.on_timeout = OnTimeout::Default;
        s.question = Some(Question {
            answer: json!({"enum": ["stable", "beta", null]}),
            remember: true,
            default: Some(default),
        });
        gate(&ctx, "pick", s).await
    });
    register(&mut rt);
    rt.launch().await.expect("launch");
    let me = me(&rt).await;
    for default in [json!("beta"), Value::Null] {
        let run = unique("silent");
        rt.start("silent", &run, default.clone())
            .await
            .expect("start");
        let resolution = outcome(&rt, &run).await.expect("finishes");
        let Resolution::Defaulted { answer, .. } = &resolution else {
            panic!("{resolution:?}");
        };
        assert_eq!(answer, &default);
        let stored = find(&rt, &gate_id(&run, "pick"))
            .await
            .expect("find")
            .expect("stored");
        assert_eq!(stored.resolution, Some(resolution.clone()));
        assert_eq!(
            stored.question.and_then(|q| q.default),
            Some(default.clone())
        );
        let late = DecisionCommand {
            answer: Some(json!("stable")),
            ..command(
                &stored_gate(&rt, &run).await,
                &format!("{run}-late"),
                Verdict::Approve,
            )
        };
        assert!(matches!(
            decide(&rt, &me, late).await,
            Err(DecideError::Conflict {
                winning: Resolution::Defaulted { .. },
                ..
            })
        ));
    }
    let log = feedback(&rt).await.expect("feedback");
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(
        log.iter().all(|f| f.by.is_none()),
        "silence answered: {log:?}"
    );
    assert_eq!(log[0].answer, json!("beta"));
    assert_eq!(log[1].answer, Value::Null);
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn stored_gate<R: DurableRuntime>(rt: &R, run: &str) -> Gate {
    find(rt, &gate_id(run, "pick"))
        .await
        .expect("find")
        .expect("stored")
}

async fn until_steps<R: DurableRuntime>(rt: &R, run: &str, n: usize) {
    let until = Instant::now() + Duration::from_secs(20);
    while rt.steps(run).await.expect("steps").len() < n {
        assert!(Instant::now() < until, "{run} never reached {n} operations");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn a_wake_up_the_store_does_not_back_passes_nothing<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;
    let before = rt.steps(&run).await.expect("steps").len();

    // A message on the gate's topic that claims an approval, with no
    // decision in the store behind it.
    rt.send(
        &run,
        &topic(&opened.id),
        json!({"verdict": "approve", "by": "local:dev"}),
        "forged",
    )
    .await
    .expect("send");
    // The run wakes, checks the store, finds the gate open and waits again.
    until_steps(&rt, &run, before + 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rt.status(&run).await, Ok(Some(RunStatus::Pending)));
    let names: Vec<String> = rt
        .steps(&run)
        .await
        .expect("steps")
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert!(
        names.iter().filter(|n| *n == "accept.decision").count() == 1,
        "one check, which found the gate open: {names:?}"
    );

    let decision = decide(
        &rt,
        &me(&rt).await,
        command(&opened, "c1", Verdict::Approve),
    )
    .await
    .expect("decided");
    assert_eq!(outcome(&rt, &run).await, Ok(Resolution::Decided(decision)));
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn a_passed_deadline_expires_the_gate_and_a_later_decision_conflicts<R: DurableRuntime>(
    mut rt: R,
) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let started = now_ms();
    let (run, opened) = start_gated(&rt, input(Some(1_000))).await;
    let deadline = opened.deadline.expect("a deadline");
    assert!(
        (started..=now_ms() + 1_000).contains(&deadline) && deadline >= opened.opened_at + 1_000,
        "the deadline is the opening time plus the timeout"
    );

    let resolution: Resolution = outcome(&rt, &run).await.expect("finishes");
    let Resolution::Expired { at, on_timeout } = resolution.clone() else {
        panic!("expected an expiry, got {resolution:?}");
    };
    assert!(at >= deadline);
    assert_eq!(on_timeout, OnTimeout::Reject);
    assert!(!resolution.approved(), "an expiry does not pass the gate");

    assert_eq!(
        decide(
            &rt,
            &me(&rt).await,
            command(&opened, "late", Verdict::Approve)
        )
        .await,
        Err(DecideError::Conflict {
            gate: opened.id.clone(),
            winning: resolution,
        })
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn a_decision_after_the_deadline_records_the_expiry<R: DurableRuntime>(rt: R) {
    // The gate's run is gone, as if atomic were offline: only the store is
    // left, and its clock still runs.
    let run = unique("offline");
    let id = gate_id(&run, "accept");
    let past = now_ms() - 1;
    let spec = spec(&input(Some(1)));
    let proposal = proposal_digest(&spec.title, &spec.show, &spec.evidence);
    let (i, r, p, approvers) = (
        id.clone(),
        run.clone(),
        proposal.clone(),
        encode(&spec.approvers).expect("encode"),
    );
    rt.control_transaction(move |mut tx| {
        let (i, r, p, a) = (i.clone(), r.clone(), p.clone(), approvers.clone());
        Box::pin(async move {
            tx.execute(
                "INSERT INTO atomic_gates (gate_id, run, workflow, step, title, show, evidence, \
                 proposal, approvers, tier, opened_at, deadline, on_timeout, state) \
                 VALUES (?, ?, 'gated', 'accept', 't', '{}', '[]', ?, ?, 'high', ?, ?, 'reject', \
                 'open')",
                &[
                    Param::Text(i),
                    Param::Text(r),
                    Param::Text(p),
                    Param::Text(a),
                    Param::Int(past - 1),
                    Param::Int(past),
                ],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("insert");
    rt.launch().await.expect("launch");
    let gate = find(&rt, &id).await.expect("find").expect("stored");
    let refused = decide(
        &rt,
        &me(&rt).await,
        command(&gate, "late", Verdict::Approve),
    )
    .await;
    let Err(DecideError::Conflict {
        winning: Resolution::Expired { at, .. },
        ..
    }) = refused
    else {
        panic!("expected the expiry as the conflict, got {refused:?}");
    };
    assert!(at >= past);
    let stored = find(&rt, &id).await.expect("find").expect("stored");
    assert!(matches!(
        stored.resolution,
        Some(Resolution::Expired { .. })
    ));
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn changed_content_cannot_reuse_an_approval<R: DurableRuntime>(mut rt: R) {
    // The workflow shows what its input says; a second run of the same
    // workflow showing different content opens its own gate, and the
    // first gate's approval does not decide it.
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (first_run, first) = start_gated(&rt, input(None)).await;
    let approved = decide(&rt, &me(&rt).await, command(&first, "c1", Verdict::Approve))
        .await
        .expect("decided");
    assert!(outcome(&rt, &first_run).await.expect("finishes").approved());

    let changed = Gated {
        show: json!({"draft": "Two units cost 2.75.", "review": "approve"}),
        evidence: vec![EVIDENCE.into()],
        timeout_ms: None,
    };
    let (second_run, second) = start_gated(&rt, changed).await;
    assert_ne!(second.proposal, first.proposal, "new content, new proposal");
    // The earlier command, sent at the new gate with its old proposal, is
    // refused: it was made on other content.
    let mut reuse = command(&first, "c9", Verdict::Approve);
    reuse.gate = second.id.clone();
    assert_eq!(
        decide(&rt, &me(&rt).await, reuse).await,
        Err(DecideError::ProposalChanged {
            gate: second.id.clone(),
            shown: first.proposal.clone(),
            current: second.proposal.clone(),
        })
    );
    assert_eq!(
        find(&rt, &second.id)
            .await
            .expect("find")
            .expect("stored")
            .resolution,
        None
    );
    let _ = approved;

    // Tampering with what a gate's row was opened on does not pass the
    // gate either: the run checks the row against what it shows.
    let id = second.id.clone();
    rt.control_transaction(move |mut tx| {
        let id = id.clone();
        Box::pin(async move {
            tx.execute(
                "UPDATE atomic_gates SET proposal = 'sha256:00' WHERE gate_id = ?",
                &[Param::Text(id)],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("tamper");
    rt.send(
        &second_run,
        &topic(&second.id),
        json!({"gate": second.id}),
        "tampered",
    )
    .await
    .expect("send");
    let refused = outcome(&rt, &second_run).await;
    assert!(
        matches!(&refused, Err(DurableError::Failed(m)) if m.contains("changed content needs a new gate")),
        "{refused:?}"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// The same title and the same shown content, with only an evidence digest
/// changed: a new proposal, and the approval made on the old evidence does
/// not carry over to it, while a new approval carrying the new proposal is
/// decided.
async fn changed_evidence_cannot_reuse_an_approval<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (first_run, first) = start_gated(&rt, input(None)).await;
    decide(&rt, &me(&rt).await, command(&first, "e1", Verdict::Approve))
        .await
        .expect("decided");
    assert!(outcome(&rt, &first_run).await.expect("finishes").approved());

    let other = "sha256:60303ae22b998861bce3b28f33eec1be758a213c86c93c076dbe9f558c11c752";
    let changed = Gated {
        evidence: vec![other.into()],
        ..input(None)
    };
    let (second_run, second) = start_gated(&rt, changed).await;
    assert_eq!((&second.title, &second.show), (&first.title, &first.show));
    assert_ne!(
        second.proposal, first.proposal,
        "new evidence, new proposal"
    );
    let mut reuse = command(&first, "e9", Verdict::Approve);
    reuse.gate = second.id.clone();
    assert_eq!(
        decide(&rt, &me(&rt).await, reuse).await,
        Err(DecideError::ProposalChanged {
            gate: second.id.clone(),
            shown: first.proposal.clone(),
            current: second.proposal.clone(),
        })
    );
    assert_eq!(
        find(&rt, &second.id)
            .await
            .expect("find")
            .expect("stored")
            .resolution,
        None
    );
    // The refusal was the old approval, not the new evidence: a command that
    // carries the second gate's own proposal decides it. And the run
    // finishes, so the shutdown below has nothing left to wait for.
    decide(
        &rt,
        &me(&rt).await,
        command(&second, &unique("e"), Verdict::Approve),
    )
    .await
    .expect("decided");
    assert!(
        outcome(&rt, &second_run)
            .await
            .expect("finishes")
            .approved()
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn redelivery_wakes_a_run_whose_decider_stopped_early<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;
    // A decision committed straight to the store, with no wake-up: what a
    // decider that stopped between the two leaves behind.
    let id = opened.id.clone();
    rt.control_transaction(move |mut tx| {
        let id = id.clone();
        Box::pin(async move {
            tx.execute(
                "UPDATE atomic_gates SET state = 'approved', decided_by = 'local:dev', \
                 decided_at = 1, command_id = 'c1' WHERE gate_id = ?",
                &[Param::Text(id)],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("decide without waking");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rt.status(&run).await, Ok(Some(RunStatus::Pending)));
    assert!(redeliver(&rt).await.expect("redeliver") >= 1);
    let resolution: Resolution = outcome(&rt, &run).await.expect("finishes");
    assert!(resolution.approved());
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[cfg(feature = "postgres-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_operator_rotation_only_changes_the_enrolling_project() {
    let schema = crate::testing::schema("operator_scope").await;
    let db = crate::Database::Postgres {
        url: schema.url().into(),
        schema: schema.name().into(),
    };
    let mut a = Durare::open(&db, Some("a"), crate::DEFAULT_VERSION, "a")
        .await
        .expect("project a");
    let b = Durare::open(&db, Some("b"), crate::DEFAULT_VERSION, "b")
        .await
        .expect("project b");
    let legacy = Durare::postgres(schema.url(), schema.name())
        .await
        .expect("legacy verifier");
    let first = HumanCredential::new(operator(), "project a secret");
    enroll(&legacy, &first).await.expect("legacy enrollment");
    assert!(
        !enrolled(&a, &operator())
            .await
            .expect("unattributed verifier")
    );
    let second = HumanCredential::new(operator(), "project b secret");
    enroll(&b, &second).await.expect("independent enrollment");
    let rotated = HumanCredential::new(operator(), "replacement for b");
    assert_eq!(
        replace_enrollment(&b, &rotated).await.expect("rotate b"),
        Enrollment::Replaced
    );
    register(&mut a);
    a.launch().await.expect("launch");
    let (run, gate) = start_gated(&a, input(None)).await;
    assert_eq!(
        decide(&a, &first, command(&gate, "legacy", Verdict::Approve)).await,
        Err(DecideError::NotEnrolled(operator())),
        "a username-only verifier cannot authorize a scoped gate"
    );
    enroll(&a, &first)
        .await
        .expect("re-enroll existing protected secret");
    for other in [&second, &rotated] {
        assert_eq!(
            decide(&a, other, command(&gate, "wrong", Verdict::Approve)).await,
            Err(DecideError::BadCredential(operator()))
        );
    }
    decide(&a, &first, command(&gate, "a", Verdict::Approve))
        .await
        .expect("project a still approves");
    assert!(outcome(&a, &run).await.expect("finished").approved());
    a.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

/// Two projects sharing one store, each on a runtime of its own: the
/// second neither lists, finds nor decides the first one's gate, nor sees
/// its run, nor wakes it, and the first does all of these for its own.
async fn a_project_sees_and_decides_only_its_own_gates_and_runs(database: crate::Database) {
    let open = |project: &'static str| {
        let database = database.clone();
        async move {
            Durare::open(&database, None, crate::DEFAULT_VERSION, project)
                .await
                .expect("engine")
        }
    };
    let mut mine = open("project-a").await;
    let theirs = open("project-b").await;
    register(&mut mine);
    mine.launch().await.expect("launch");
    let (run, gate) = start_gated(&mine, input(None)).await;
    // Project B: no such gate, and no such run.
    assert!(
        gates(&theirs, GateFilter::default())
            .await
            .expect("gates")
            .iter()
            .all(|g| g.id != gate.id),
        "project B lists project A's gate"
    );
    assert!(find(&theirs, &gate.id).await.expect("find").is_none());
    assert_eq!(
        decide(
            &theirs,
            &me(&theirs).await,
            command(&gate, "b1", Verdict::Approve)
        )
        .await,
        Err(DecideError::NoSuchGate(gate.id.clone()))
    );
    assert!(theirs.own_run_record(&run).await.expect("record").is_none());
    assert!(mine.own_run_record(&run).await.expect("record").is_some());
    let listed = gates(&mine, GateFilter::default()).await.expect("gates");
    assert!(listed.iter().any(|g| g.id == gate.id), "{listed:?}");
    // Retention keeps every project's evidence, whoever asks.
    assert!(
        pinned_evidence(&theirs)
            .await
            .expect("pinned")
            .contains(&EVIDENCE.to_owned()),
        "another project's evidence is not kept"
    );
    // Decided by its project, the decision is not B's to read back: the
    // same command, sent by B, finds no gate.
    let (decided_run, decided) = start_gated(&mine, input(None)).await;
    decide(
        &mine,
        &me(&mine).await,
        command(&decided, "a1", Verdict::Approve),
    )
    .await
    .expect("decided");
    assert_eq!(
        decide(
            &theirs,
            &me(&theirs).await,
            command(&decided, "a1", Verdict::Approve)
        )
        .await,
        Err(DecideError::NoSuchGate(decided.id.clone()))
    );
    assert!(
        outcome(&mine, &decided_run)
            .await
            .expect("finishes")
            .approved()
    );
    // A run id another project recorded first, with no run behind it, as
    // one that stopped before its run began leaves it, stays theirs.
    let taken = unique("taken");
    let id = taken.clone();
    theirs
        .control_transaction(move |mut tx| {
            let id = id.clone();
            Box::pin(async move {
                tx.execute(
                    "INSERT INTO atomic_run_projects (run_id, project) VALUES (?, 'project-b')",
                    &[Param::Text(id)],
                )
                .await
                .map(|_| ())
            })
        })
        .await
        .expect("a row of B's");
    assert!(mine.run_id_taken_elsewhere(&taken).await.expect("taken"));
    let refused = mine
        .start("gated", &taken, input(None))
        .await
        .expect_err("refused");
    assert!(
        refused
            .to_string()
            .contains("taken in this store by another project"),
        "{refused}"
    );
    assert!(
        mine.run_record(&taken).await.expect("record").is_none(),
        "it ran"
    );
    // A decision recorded with no wake-up: only its own project's runtime
    // wakes the run.
    let id = gate.id.clone();
    mine.control_transaction(move |mut tx| {
        let id = id.clone();
        Box::pin(async move {
            tx.execute(
                "UPDATE atomic_gates SET state = 'approved', decided_by = 'local:dev', \
                 decided_at = 1, command_id = 'c1' WHERE gate_id = ?",
                &[Param::Text(id)],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("decide without waking");
    assert_eq!(redeliver(&theirs).await.expect("redeliver"), 0);
    assert!(redeliver(&mine).await.expect("redeliver") >= 1);
    assert!(outcome(&mine, &run).await.expect("finishes").approved());
    mine.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    theirs
        .shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_sees_and_decides_only_its_own_gates_and_runs_on_sqlite() {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_gate_projects")));
    a_project_sees_and_decides_only_its_own_gates_and_runs(crate::Database::Sqlite(path)).await
}

#[cfg(feature = "postgres-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_sees_and_decides_only_its_own_gates_and_runs_on_postgres() {
    let schema = crate::testing::schema("gate_projects").await;
    a_project_sees_and_decides_only_its_own_gates_and_runs(crate::Database::Postgres {
        url: schema.url().to_owned(),
        schema: schema.name().to_owned(),
    })
    .await
}

/// Two projects on one store whose processes share an executor identity,
/// as one set in user configuration makes them: project B neither lists
/// nor recovers project A's unfinished run, and A recovers its own run as
/// before.
async fn a_project_neither_lists_nor_recovers_anothers_runs(database: crate::Database) {
    let open = |project: &'static str| {
        let database = database.clone();
        async move {
            Durare::open(
                &database,
                Some("shared-executor"),
                crate::DEFAULT_VERSION,
                project,
            )
            .await
            .expect("engine")
        }
    };
    let mut mine = open("project-a").await;
    register(&mut mine);
    // A run left unfinished, as a crash leaves one, for recovery.
    let tries = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = tries.clone();
    mine.register(
        "counted",
        move |_ctx: <Durare as DurableRuntime>::Context, (): ()| {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        },
    );
    mine.launch().await.expect("launch");
    let run = unique("counted");
    mine.start("counted", &run, ()).await.expect("start");
    mine.result::<()>(&run).await.expect("finished");
    let id = run.clone();
    mine.control_transaction(move |mut tx| {
        let id = id.clone();
        Box::pin(async move {
            tx.execute(
                "UPDATE workflow_status SET status = 'PENDING' WHERE workflow_uuid = ?",
                &[Param::Text(id)],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("unfinished");
    let theirs = open("project-b").await;
    assert!(
        theirs
            .unfinished()
            .await
            .expect("unfinished")
            .iter()
            .any(|r| r.id == run),
        "the run is in the store"
    );
    assert!(
        theirs
            .own_unfinished()
            .await
            .expect("own unfinished")
            .iter()
            .all(|r| r.id != run),
        "project B lists project A's run"
    );
    let refused = theirs.recover().await.expect_err("project B recovers");
    assert!(
        refused.to_string().contains("of another project"),
        "{refused}"
    );
    assert!(!refused.to_string().contains(&run), "it names A's run");
    assert_eq!(tries.load(Ordering::SeqCst), 1, "project B ran A's run");
    assert!(
        mine.own_unfinished()
            .await
            .expect("own unfinished")
            .iter()
            .any(|r| r.id == run)
    );
    assert_eq!(mine.recover().await.expect("recover"), 1);
    mine.result::<()>(&run).await.expect("recovered");
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    mine.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    theirs
        .shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_neither_lists_nor_recovers_anothers_runs_on_sqlite() {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_shared_executor")));
    a_project_neither_lists_nor_recovers_anothers_runs(crate::Database::Sqlite(path)).await
}

#[cfg(feature = "postgres-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_neither_lists_nor_recovers_anothers_runs_on_postgres() {
    let schema = crate::testing::schema("shared_executor").await;
    a_project_neither_lists_nor_recovers_anothers_runs(crate::Database::Postgres {
        url: schema.url().to_owned(),
        schema: schema.name().to_owned(),
    })
    .await
}

/// A run already in the store with no project's row, as one recorded
/// before runs had projects is on a shared store, keeps its id: a project
/// that starts a run with it is refused, and the run does not become its.
async fn a_run_of_no_project_keeps_its_id(database: crate::Database) {
    // The project's runtime first: on SQLite, opening one adopts every run
    // of no project already there.
    let mut mine = Durare::open(&database, None, crate::DEFAULT_VERSION, "project-a")
        .await
        .expect("engine");
    let mut none = match &database {
        crate::Database::Sqlite(path) => Durare::sqlite(path).await,
        crate::Database::Postgres { url, schema } => Durare::postgres(url, schema).await,
    }
    .expect("engine for no project");
    register(&mut mine);
    register(&mut none);
    mine.launch().await.expect("launch");
    none.launch().await.expect("launch");
    let (run, _) = start_gated(&none, input(None)).await;
    let refused = mine
        .start("gated", &run, input(None))
        .await
        .expect_err("a run of no project's id");
    assert!(
        refused.to_string().contains("a run of no project"),
        "{refused}"
    );
    assert!(
        mine.own_run_record(&run).await.expect("record").is_none(),
        "the run became the project's"
    );
    assert!(none.own_run_record(&run).await.expect("record").is_some());
    mine.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    none.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_no_project_keeps_its_id_on_sqlite() {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_unowned_id")));
    a_run_of_no_project_keeps_its_id(crate::Database::Sqlite(path)).await
}

#[cfg(feature = "postgres-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_of_no_project_keeps_its_id_on_postgres() {
    let schema = crate::testing::schema("unowned_id").await;
    a_run_of_no_project_keeps_its_id(crate::Database::Postgres {
        url: schema.url().to_owned(),
        schema: schema.name().to_owned(),
    })
    .await
}

/// A local SQLite store's runs recorded for no project, as before runs had
/// one, or under an older name of the project's (`<old name>/<state id>`, as
/// before its manifest was renamed), become the project's when atomic opens
/// the store for it: their gates are listed and the runs shown. Another
/// project's run is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_stores_old_runs_become_the_projects() {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_gate_adopt")));
    let database = crate::Database::Sqlite(path.clone());
    // A run started for `key`, and its gate.
    let started = |key: Option<&'static str>| {
        let database = database.clone();
        let path = path.clone();
        async move {
            let mut rt = match key {
                Some(key) => Durare::open(&database, None, crate::DEFAULT_VERSION, key)
                    .await
                    .expect("engine"),
                None => Durare::sqlite(&path).await.expect("engine"),
            };
            register(&mut rt);
            rt.launch().await.expect("launch");
            let started = start_gated(&rt, input(None)).await;
            rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
            started
        }
    };
    // Under an older name of the project, as before its manifest was
    // renamed; another project's; and, last, one from before runs had a
    // project.
    let renamed = started(Some("old-name/the-project-0123")).await;
    let foreign = started(Some("notes/another-project-4567")).await;
    let unowned = started(None).await;
    let opened = Durare::open(
        &database,
        None,
        crate::DEFAULT_VERSION,
        "notes/the-project-0123",
    )
    .await
    .expect("engine");
    for (run, gate) in [&unowned, &renamed] {
        assert!(
            opened.own_run_record(run).await.expect("record").is_some(),
            "{run}"
        );
        assert!(
            find(&opened, &gate.id).await.expect("find").is_some(),
            "{run}"
        );
    }
    let (run, gate) = &foreign;
    assert!(
        opened.own_run_record(run).await.expect("record").is_none(),
        "{run}"
    );
    assert!(
        find(&opened, &gate.id).await.expect("find").is_none(),
        "{run}"
    );
    opened
        .shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
}

/// A renamed project's runs are matched by its id's characters, not its
/// bytes: those of a project whose directory name is not ASCII are adopted
/// too, with no run of no project in the store to adopt beside them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_private_stores_renamed_runs_are_matched_by_characters() {
    let path = std::env::temp_dir().join(format!("{}.db", unique("atomic_gate_adopt_utf8")));
    let database = crate::Database::Sqlite(path);
    let mut old = Durare::open(&database, None, crate::DEFAULT_VERSION, "old/projét-ü-0123")
        .await
        .expect("engine");
    register(&mut old);
    old.launch().await.expect("launch");
    let (run, gate) = start_gated(&old, input(None)).await;
    old.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    let opened = Durare::open(
        &database,
        None,
        crate::DEFAULT_VERSION,
        "notes/projét-ü-0123",
    )
    .await
    .expect("engine");
    assert!(
        opened.own_run_record(&run).await.expect("record").is_some(),
        "the renamed project's run"
    );
    assert!(find(&opened, &gate.id).await.expect("find").is_some());
    opened
        .shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
}

#[test]
fn the_proposal_digest_ignores_key_order_and_sees_every_change() {
    let a = json!({"b": 1, "a": {"y": [1, 2], "x": null}});
    let b: Value =
        serde_json::from_str(r#"{"a": {"x": null, "y": [1, 2]}, "b": 1}"#).expect("json");
    let e = vec![EVIDENCE.to_owned()];
    assert_eq!(proposal_digest("t", &a, &e), proposal_digest("t", &b, &e));
    assert_ne!(proposal_digest("t", &a, &e), proposal_digest("u", &a, &e));
    assert_ne!(proposal_digest("t", &a, &e), proposal_digest("t", &a, &[]));
    assert_ne!(
        proposal_digest("t", &a, &e),
        proposal_digest("t", &json!({"b": 2, "a": {"y": [1, 2], "x": null}}), &e)
    );
}

/// Run the test workflow through an approval. Returns the run, its gate and
/// the position of the step that read the decision.
async fn approved_run(rt: &Durare) -> (String, Gate, i32) {
    let (run, opened) = start_gated(rt, input(None)).await;
    decide(
        rt,
        &me(rt).await,
        command(&opened, &unique("c"), Verdict::Approve),
    )
    .await
    .expect("decided");
    assert!(outcome(rt, &run).await.expect("finishes").approved());
    let decision = rt
        .steps(&run)
        .await
        .expect("steps")
        .into_iter()
        .rfind(|s| s.name == "accept.decision")
        .expect("a decision step")
        .step_id;
    (run, opened, decision)
}

/// A copy of gate `from`'s row under gate id `id`, still naming `from`'s run:
/// an approval someone wrote for another run.
async fn copy_gate_row(rt: &Durare, from: &str, id: &str) {
    let (from, id) = (from.to_owned(), id.to_owned());
    rt.control_transaction(move |mut tx| {
        let (from, id) = (from.clone(), id.clone());
        Box::pin(async move {
            let rest = "run, workflow, step, title, show, evidence, proposal, approvers, tier, \
                        opened_at, deadline, on_timeout, state, decided_by, decided_at, comment, \
                        command_id";
            tx.execute(
                &format!(
                    "INSERT INTO atomic_gates (gate_id, {rest}) \
                     SELECT ?, {rest} FROM atomic_gates WHERE gate_id = ?"
                ),
                &[Param::Text(id), Param::Text(from)],
            )
            .await
            .map(|_| ())
        })
    })
    .await
    .expect("copy the row");
}

async fn a_forked_run_does_not_reuse_the_original_approval(mut rt: Durare) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened, decision) = approved_run(&rt).await;

    // A fork from the decision step copies the gate's opening and its
    // recorded wake-up, and reads the decision again, in the fork's name.
    let fork = unique("fork");
    rt.engine
        .fork_workflow::<Value>(&run, decision, durare::WorkflowOptions::with_id(&fork))
        .await
        .expect("fork");
    let refused = outcome(&rt, &fork).await;
    assert!(
        matches!(&refused, Err(DurableError::Failed(m)) if m.contains("is not in the gate store")),
        "{refused:?}"
    );

    // And an approval copied into the fork's gate id still names the
    // original run, so it does not pass either.
    let copied = unique("fork");
    copy_gate_row(&rt, &opened.id, &gate_id(&copied, "accept")).await;
    rt.engine
        .fork_workflow::<Value>(&run, decision, durare::WorkflowOptions::with_id(&copied))
        .await
        .expect("fork");
    let refused = outcome(&rt, &copied).await;
    assert!(
        matches!(&refused, Err(DurableError::Failed(m)) if m.contains(&format!("belongs to run {run}"))),
        "{refused:?}"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn an_imported_run_does_not_reuse_an_exported_approval(mut rt: Durare) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, _, decision) = approved_run(&rt).await;

    // Export the approved run and import it under a new id, unfinished, with
    // its checkpoints up to the decision: everything a forged import could
    // say, including a recorded wake-up.
    let forged = unique("imported");
    let mut exported = rt
        .engine
        .export_workflow(&run, false)
        .await
        .expect("export");
    for w in &mut exported {
        w.workflow_status
            .insert("workflow_uuid".into(), json!(forged.clone()));
        w.workflow_status.insert("status".into(), json!("PENDING"));
        w.workflow_status.insert("output".into(), Value::Null);
        w.operation_outputs.retain(|o| {
            o.get("function_id")
                .and_then(Value::as_i64)
                .is_some_and(|f| f < i64::from(decision))
        });
        for o in &mut w.operation_outputs {
            o.insert("workflow_uuid".into(), json!(forged.clone()));
        }
        for table in [
            &mut w.workflow_events,
            &mut w.workflow_events_history,
            &mut w.streams,
        ] {
            table.clear();
        }
    }
    rt.engine.import_workflow(&exported).await.expect("import");
    rt.recover().await.expect("recover");
    let refused = outcome(&rt, &forged).await;
    assert!(
        matches!(&refused, Err(DurableError::Failed(m)) if m.contains("is not in the gate store")),
        "{refused:?}"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

macro_rules! on_backend {
    ($backend:ident, $($name:ident),+ $(,)?) => {
        mod $backend {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $name() {
                    // The schema, if any, outlives the engine.
                    let (rt, _schema) = super::backends::$backend().await;
                    super::$name(rt).await
                }
            )+
        }
    };
}

on_backend!(
    sqlite,
    a_gate_is_opened_listed_and_decided,
    a_replayed_decision_returns_the_original_and_another_conflicts,
    only_an_approver_on_the_shown_proposal_decides,
    only_the_enrolled_credential_decides,
    only_the_enrolled_credential_authenticates,
    a_question_gate_takes_only_an_answer_that_fits,
    silence_selects_a_questions_default,
    a_wake_up_the_store_does_not_back_passes_nothing,
    a_passed_deadline_expires_the_gate_and_a_later_decision_conflicts,
    a_decision_after_the_deadline_records_the_expiry,
    changed_content_cannot_reuse_an_approval,
    changed_evidence_cannot_reuse_an_approval,
    redelivery_wakes_a_run_whose_decider_stopped_early,
    a_forked_run_does_not_reuse_the_original_approval,
    an_imported_run_does_not_reuse_an_exported_approval,
    importing_a_decision_checkpoint_does_not_authorize_another_run,
    a_fork_after_the_decision_still_requires_its_own_approval,
    an_approved_gate_replays_in_its_original_run,
    concurrent_replays_return_one_recorded_decision,
);

#[cfg(feature = "postgres-tests")]
on_backend!(
    postgres,
    a_gate_is_opened_listed_and_decided,
    a_replayed_decision_returns_the_original_and_another_conflicts,
    only_an_approver_on_the_shown_proposal_decides,
    only_the_enrolled_credential_decides,
    only_the_enrolled_credential_authenticates,
    a_question_gate_takes_only_an_answer_that_fits,
    silence_selects_a_questions_default,
    a_wake_up_the_store_does_not_back_passes_nothing,
    a_passed_deadline_expires_the_gate_and_a_later_decision_conflicts,
    a_decision_after_the_deadline_records_the_expiry,
    changed_content_cannot_reuse_an_approval,
    changed_evidence_cannot_reuse_an_approval,
    redelivery_wakes_a_run_whose_decider_stopped_early,
    a_forked_run_does_not_reuse_the_original_approval,
    an_imported_run_does_not_reuse_an_exported_approval,
    importing_a_decision_checkpoint_does_not_authorize_another_run,
    a_fork_after_the_decision_still_requires_its_own_approval,
    an_approved_gate_replays_in_its_original_run,
    concurrent_replays_return_one_recorded_decision,
);

async fn importing_a_decision_checkpoint_does_not_authorize_another_run(mut rt: Durare) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (run, opened, _) = approved_run(&rt).await;
    for rejected_row in [false, true] {
        let forged = unique("complete_import");
        if rejected_row {
            let id = gate_id(&forged, "accept");
            copy_gate_row(&rt, &opened.id, &id).await;
            let current_run = forged.clone();
            rt.control_transaction(move |mut tx| {
                let (id, run) = (id.clone(), current_run.clone());
                Box::pin(async move {
                    tx.execute(
                        "UPDATE atomic_gates SET run = ?, state = 'rejected' WHERE gate_id = ?",
                        &[Param::Text(run), Param::Text(id)],
                    )
                    .await
                    .map(|_| ())
                })
            })
            .await
            .expect("a rejection for the imported run");
        }
        let mut exported = rt
            .engine
            .export_workflow(&run, false)
            .await
            .expect("export");
        for workflow in &mut exported {
            workflow
                .workflow_status
                .insert("workflow_uuid".into(), json!(forged.clone()));
            workflow
                .workflow_status
                .insert("status".into(), json!("PENDING"));
            workflow
                .workflow_status
                .insert("output".into(), Value::Null);
            // Keep all checkpoints, including the transaction that checked the gate store.
            for operation in &mut workflow.operation_outputs {
                operation.insert("workflow_uuid".into(), json!(forged.clone()));
            }
            workflow.workflow_events.clear();
            workflow.workflow_events_history.clear();
            workflow.streams.clear();
        }
        rt.engine.import_workflow(&exported).await.expect("import");
        rt.recover().await.expect("recover");
        let result = outcome(&rt, &forged).await;
        if rejected_row {
            assert!(
                matches!(
                    result,
                    Ok(Resolution::Decided(Decision {
                        verdict: Verdict::Reject,
                        ..
                    }))
                ),
                "the checkpoint overrode the store's rejection: {result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(DurableError::Failed(_))),
                "new run reused an approval without its own gate-store row: {result:?}"
            );
        }
    }
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn a_fork_after_the_decision_still_requires_its_own_approval(mut rt: Durare) {
    rt.register(
        "gated",
        |ctx: crate::runtime::DurareContext, input: Gated| async move {
            let resolution = gate(&ctx, "accept", spec(&input)).await?;
            ctx.step("after-gate", |_| async { Ok(()) }).await?;
            Ok(resolution)
        },
    );
    rt.launch().await.expect("launch");
    let (run, _, decision) = approved_run(&rt).await;
    let fork = unique("fork_after_decision");
    rt.engine
        .fork_workflow::<Value>(&run, decision + 1, durare::WorkflowOptions::with_id(&fork))
        .await
        .expect("fork after decision");
    let result = outcome(&rt, &fork).await;
    assert!(
        matches!(result, Err(DurableError::Failed(_))),
        "fork reused the cached approval: {result:?}"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn an_approved_gate_replays_in_its_original_run(mut rt: Durare) {
    let executions = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = executions.clone();
    rt.register(
        "gated",
        move |ctx: crate::runtime::DurareContext, input: Gated| {
            let counter = counter.clone();
            async move {
                let resolution = gate(&ctx, "accept", spec(&input)).await?;
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(DurableError::Interrupted(
                        "resume after authorization".into(),
                    ));
                }
                Ok(resolution)
            }
        },
    );
    rt.launch().await.expect("launch");
    let (run, opened) = start_gated(&rt, input(None)).await;
    decide(
        &rt,
        &me(&rt).await,
        command(&opened, &unique("decision"), Verdict::Approve),
    )
    .await
    .expect("decide");
    assert!(matches!(
        outcome(&rt, &run).await,
        Err(DurableError::Interrupted(_))
    ));
    let steps = rt.steps(&run).await.expect("steps");
    rt.recover().await.expect("recover");
    assert!(outcome(&rt, &run).await.expect("recovered gate").approved());
    assert_eq!(executions.load(Ordering::SeqCst), 2);
    assert_eq!(
        rt.steps(&run).await.expect("steps").len(),
        steps.len(),
        "revalidation must not add durable operations"
    );
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

async fn concurrent_replays_return_one_recorded_decision<R: DurableRuntime>(mut rt: R) {
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (_, opened) = start_gated(&rt, input(None)).await;
    let cmd = command(&opened, &unique("same_command"), Verdict::Approve);
    let person = me(&rt).await;
    let (a, b) = tokio::join!(decide(&rt, &person, cmd.clone()), decide(&rt, &person, cmd));
    assert_eq!(a.expect("first caller"), b.expect("replayed caller"));
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
}

#[cfg(feature = "postgres-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_raced_command_id_cannot_decide_another_gate_on_postgres() {
    use sqlx::Connection;
    let guard = crate::testing::schema("command_race").await;
    let (url, schema) = (guard.url().to_owned(), guard.name().to_owned());
    let separator = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{separator}application_name={schema}");
    let mut rt = Durare::postgres(&url, &schema).await.expect("engine");
    register(&mut rt);
    rt.launch().await.expect("launch");
    let (_, gate_a) = start_gated(&rt, input(None)).await;
    let (_, gate_b) = start_gated(&rt, input(None)).await;
    let rt = std::sync::Arc::new(rt);
    let mut connection = sqlx::PgConnection::connect(&url).await.expect("connection");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("SET search_path TO {schema}")))
        .execute(&mut connection)
        .await
        .expect("schema");
    let mut monitor = sqlx::PgConnection::connect(&url).await.expect("monitor");
    let mut lock = connection.begin().await.expect("lock transaction");
    sqlx::query("SELECT gate_id FROM atomic_gates WHERE gate_id = $1 FOR UPDATE")
        .bind(&gate_a.id)
        .fetch_one(&mut *lock)
        .await
        .expect("lock gate A");
    let command_id = unique("same_command");
    let request_a = command(&gate_a, &command_id, Verdict::Approve);
    let person = me(rt.as_ref()).await;
    let raced_rt = rt.clone();
    let raced_person = person.clone();
    let first =
        tokio::spawn(async move { decide(raced_rt.as_ref(), &raced_person, request_a).await });
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock' AND query LIKE 'UPDATE atomic_gates SET state = %'")
            .bind(&schema).fetch_one(&mut monitor).await.expect("waiting queries");
        if blocked > 0 {
            break;
        }
        assert!(
            Instant::now() < until,
            "decide A never blocked on its gate update"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    decide(
        rt.as_ref(),
        &person,
        command(&gate_b, &command_id, Verdict::Approve),
    )
    .await
    .expect("B wins command id");
    lock.commit().await.expect("unlock gate A");
    let rejected = first.await.expect("decider task");
    assert!(
        matches!(rejected, Err(DecideError::CommandReused(_))),
        "{rejected:?}"
    );
    let stored = find(rt.as_ref(), &gate_a.id)
        .await
        .expect("find")
        .expect("gate A");
    rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
    assert!(
        stored.resolution.is_none(),
        "command reuse returned an error but durably decided gate A: {:?}",
        stored.resolution
    );
}

#[test]
fn evidence_is_a_lowercase_content_digest_as_the_store_names_it() {
    let hex = "ab".repeat(32);
    assert!(is_digest(&format!("sha256:{hex}")));
    assert!(!is_digest(&format!("sha256:{}", hex.to_uppercase())));
    assert!(!is_digest(&format!("sha256:{}", &hex[1..])));
    assert!(!is_digest(&hex));
}
