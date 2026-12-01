// SPDX-License-Identifier: Apache-2.0

use super::{
    CODEX_FIXTURE_JOURNAL as RUN, RENDERER_GRAPH, Scratch, ScriptedHost, hosted_journal, process,
};
use atomic_app::metering::RunBudget;
use atomic_core::{
    Sandbox,
    budget::{Budget, BudgetSettings, CallBound},
    codex::{
        CodexPaths, HostedTurnStatus, ModelEndpoint, StateGuard, TurnSpec, observe_hosted_turn,
    },
    git::Signature,
    renderer_child::CHANNEL_MESSAGE_LIMIT,
    renderer_parent::{RendererTransport, Termination},
    runtime::{Artifacts, CodexRuntime, run_turn_with_report},
    testing::{FakeModel, Reply, on_codex_runtime},
    usage::Call,
};
use atomic_durable::{
    DurableError, DurableRuntime, Durare,
    renderer_journal::{FoldPage, Projection},
};
use atomic_exec::{Backend, LocalBackend};
use atomic_graph::{
    renderer_admission::{
        DispatchState, ObservedTurn, TurnAuthority, TurnDecline, advance_journal_head,
    },
    sqlite::SqliteStore,
    store::{Actor, GraphStore, Lease},
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

const ENTRY: &str = "atomic-renderer:///hosted-turn-crash.mjs";
const MARKER: &str = "crash-marker.txt";
const MARKER_TEXT: &str = "one tool invocation\n";
const OUTPUT: &str = "Recorded the fixture marker.";
const WAIT: Duration = Duration::from_secs(20);

struct ProviderGate(PathBuf);

impl ProviderGate {
    fn release(&self) {
        fs::write(&self.0, []).expect("release the outstanding provider response");
    }
}

impl Drop for ProviderGate {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, []);
    }
}

fn modules() -> Map<String, Value> {
    let graph: Value = serde_json::from_str(RENDERER_GRAPH).expect("captured graph");
    let mut modules = graph["modules"].as_object().expect("modules").clone();
    modules.insert(ENTRY.into(), include_str!("hosted_turn_crash.mjs").into());
    modules
}

fn environment(epoch: i64) -> Value {
    json!({"NODE_ENV": "production", "EPOCH": epoch.to_string()})
}

fn run_renderer(
    epoch: i64,
    mut answer: impl FnMut(&Value) -> Result<Value, &'static str> + Send + 'static,
) -> process::Run {
    process::run_graph(ENTRY, modules(), environment(epoch), move |call| {
        answer(call).map_err(|message| ("unavailable", message))
    })
}

fn fold(projection: &Projection, epoch: i64, params: &Value) -> Result<Value, &'static str> {
    assert_eq!(params["journal"], RUN);
    let after = params["after"].as_u64();
    let page: FoldPage = serde_json::from_value(params["page"].clone()).expect("fold page");
    if after == Some(projection.head())
        && let Some(wait_ms) = params["waitMs"].as_u64()
    {
        std::thread::sleep(Duration::from_millis(wait_ms.min(5)));
    }
    projection
        .fold(epoch, after, Some(page), CHANNEL_MESSAGE_LIMIT)
        .map_err(|(_, reason)| reason)
}

async fn append(
    journal: &Durare,
    lease: &Lease,
    worker: &str,
    call: &Value,
    head: u64,
    entries: Vec<Value>,
) -> Value {
    // RPC IDs start over on a new connection. Durare receipts span both children.
    let receipt = json!({"id": format!("{worker}:{}", call["id"])});
    hosted_journal::append(journal, lease, &receipt, head, entries).await
}

/// Drive the first renderer through the frozen input append and keep its
/// outstanding turn request unanswered while the host starts Codex.
async fn start_renderer(journal: &Durare, lease: &Lease) -> (RendererTransport, Value) {
    let mut child = process::spawn_graph(ENTRY, modules(), environment(lease.epoch))
        .await
        .expect("start the first renderer");
    loop {
        let frame = child
            .reader
            .receive()
            .await
            .expect("receive first renderer frame")
            .expect("first renderer still alive");
        let call: Value = serde_json::from_str(&frame).expect("first renderer call");
        let result = match call["method"].as_str() {
            Some("hello") => json!({"protocol": 1, "host": "durare-hosted-crash"}),
            Some("fold") => fold(
                &hosted_journal::project(journal).await.0,
                lease.epoch,
                &call["params"],
            )
            .expect("serve first renderer fold"),
            Some("append") => {
                let (projection, _) = hosted_journal::project(journal).await;
                let head = projection.head();
                let mut host = ScriptedHost {
                    entries: projection.entries().to_vec(),
                };
                host.answer(&call).expect("record first renderer input");
                let entries = host
                    .entries
                    .split_off(usize::try_from(head).expect("journal head"));
                append(journal, lease, "source", &call, head, entries).await
            }
            Some("turn") => return (child, call["params"].clone()),
            _ => panic!("unexpected first renderer call: {call}"),
        };
        child
            .writer
            .send(&json!({"id": call["id"], "result": result}))
            .await
            .expect("send first renderer reply");
    }
}

pub(super) fn run() {
    on_codex_runtime(async {
        let scratch = Scratch(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "atomic-renderer-live-crash-{:016x}",
            getrandom::u64().expect("fixture directory nonce")
        )));
        fs::create_dir(&scratch.0).expect("create fixture root");
        let root = fs::canonicalize(&scratch.0).expect("resolve fixture directory");
        for directory in ["bin", "codex"] {
            fs::create_dir(root.join(directory)).expect("create fixture directory");
        }
        let linux_sandbox = root.join("bin/codex-linux-sandbox");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_atomic"), &linux_sandbox)
            .expect("sandbox helper");
        let (trees, base) = super::hosted_until::fixture_worktrees(&root, &[]);
        let worktree = trees
            .prepare(RUN, "live-crash-fixture", &base)
            .expect("prepare the isolated Git worktree");
        let gate = ProviderGate(root.join("provider-can-finish"));
        let model = Arc::new(
            FakeModel::start(vec![
                Reply::Tool {
                    name: "exec_command".into(),
                    arguments: json!({
                        "cmd": format!("printf 'one tool invocation\\n' >> {MARKER}"),
                        "yield_time_ms": 20000,
                    }),
                },
                Reply::Gated {
                    file: gate.0.clone(),
                    reply: Box::new(Reply::Text(OUTPUT.into())),
                },
            ])
            .await
            .expect("scripted model endpoint"),
        );
        let backend = Backend::connect(LocalBackend::in_dir(root.join("scratch")))
            .expect("local execution backend");
        let database = root.join("journal.sqlite");
        let start = SystemTime::now();
        let elapsed = Arc::new(AtomicU64::new(0));
        let clock = elapsed.clone();
        let graph = SqliteStore::open(&database, move || {
            start + Duration::from_secs(clock.load(Ordering::Relaxed))
        })
        .expect("open the graph on the Durare journal database");
        let (journal, lease) = hosted_journal::start_with_graph(&database, &graph, vec![]).await;
        assert_eq!(lease.epoch, 1);
        let budget = RunBudget::new(
            journal.ledger(),
            Arc::new(BudgetSettings {
                call: CallBound {
                    input_tokens: 128,
                    output_tokens: 128,
                    minutes: 1.0,
                },
                ..BudgetSettings::default()
            }),
            &Budget::default(),
            &["gpt-5"],
        )
        .expect("host-owned turn budget");
        let atom = budget
            .atom(&Budget::default(), "gpt-5")
            .expect("resolve coder caps");

        let (child, params) = tokio::time::timeout(WAIT, start_renderer(&journal, &lease))
            .await
            .expect("first renderer committed and requested its turn");
        let turn_key = json!([{"name": RUN}, {"name": "coder"}, {"name": "$turn", "id": "1"}]);
        assert_eq!(params["key"], turn_key);
        assert_eq!(params["agent"]["worktree"], "live-crash-fixture");
        assert_eq!(params.get("after"), None);
        let (projection, steps) = hosted_journal::project(&journal).await;
        let prefix = projection.entries().to_vec();
        assert_eq!(prefix.len(), 2, "the two frozen reads precede the turn");
        let step = hosted_journal::turn_input_step(&steps, &turn_key);
        let authority = TurnAuthority::new(lease.clone(), RUN.into(), projection, params.clone())
            .expect("bind the first turn to the Durare claim");
        let request = authority.request_id().expect("logical turn request");
        let (meter, admitted) =
            budget.renderer_meter(&step, &atom, authority.clone(), journal.clone());
        let runtime = CodexRuntime {
            paths: CodexPaths::with_helpers(env!("CARGO_BIN_EXE_atomic").into(), linux_sandbox),
            codex_home: root.join("codex"),
            cwd: worktree.path.clone(),
            endpoint: ModelEndpoint {
                base_url: model.base_url(),
                model: "gpt-5".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: Artifacts::none(),
            meter,
            guard: StateGuard::NoProjectState,
            caches: None,
            sessions: None,
        };
        let spec = TurnSpec {
            developer_instructions: Some(
                params["agent"]["instructions"]
                    .as_str()
                    .expect("frozen instructions")
                    .to_owned(),
            ),
            prompt: params["input"].as_str().expect("frozen input").to_owned(),
            sandbox: Sandbox::WorkspaceWrite,
            ..TurnSpec::default()
        };
        let hosted = tokio::spawn({
            let runtime = runtime.clone();
            async move { run_turn_with_report(&runtime, &backend, &spec).await }
        });
        tokio::time::timeout(WAIT, async {
            while model.calls() < 2 {
                assert!(
                    !hosted.is_finished(),
                    "Codex exited before the after-tool request"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("Codex reached the gated request after its sandbox tool");
        assert_eq!(model.calls(), 2);
        assert!(!gate.0.exists(), "the provider response is still blocked");
        assert_eq!(
            fs::read_to_string(worktree.path.join(MARKER)).expect("sandbox tool wrote marker"),
            MARKER_TEXT
        );
        let dispatch = authority
            .dispatch_state(journal.as_ref())
            .await
            .expect("durable handoff");
        let Some(DispatchState::MayHaveSent {
            attempt: 1,
            thread_id,
            input_id,
        }) = dispatch.as_ref()
        else {
            panic!(
                "expected the original dispatched turn while the provider is waiting: {dispatch:?}"
            );
        };
        let active = observe_hosted_turn(&runtime, thread_id, input_id)
            .await
            .expect("inspect the live hosted turn")
            .expect("find the exact dispatched input before the renderer dies");
        assert_eq!(active.status, HostedTurnStatus::InProgress);
        assert!(!hosted.is_finished());
        let pending = journal
            .ledger()
            .attempts(RUN)
            .await
            .expect("reserved usage for the live tool turn");
        let [attempt] = pending.as_slice() else {
            panic!("one reserved live attempt: {pending:?}");
        };
        assert_eq!(attempt.request, request);
        assert_eq!(attempt.attempt, 1);
        assert_eq!(attempt.state, "reserved");
        let original_reservation = attempt.reserved;

        let RendererTransport {
            process,
            writer,
            reader,
        } = child;
        process.cancel();
        let crash = process.wait().await.expect("reap only the first renderer");
        assert_eq!(
            crash.termination,
            Termination::Cancelled,
            "{}",
            crash.stderr
        );
        assert_eq!(
            crash.status.signal(),
            Some(libc::SIGKILL),
            "{}",
            crash.stderr
        );
        drop((writer, reader));
        assert!(
            !hosted.is_finished(),
            "the host-owned turn survived the renderer"
        );
        assert_eq!(
            hosted_journal::project(&journal).await.0.entries(),
            prefix.as_slice()
        );

        let claim_replacement = || {
            graph.claim(
                Actor::agent("fixture-replacement"),
                "fixture-replacement".into(),
                RUN.into(),
                hosted_journal::LEASE_TTL,
            )
        };
        assert_eq!(
            claim_replacement()
                .await
                .expect("try while the claim is live"),
            None
        );
        elapsed.store(hosted_journal::LEASE_TTL.as_secs() + 1, Ordering::Relaxed);
        let replacement_lease = claim_replacement()
            .await
            .expect("reclaim the expired graph lease")
            .expect("acquire a replacement graph lease");
        assert_eq!(replacement_lease.item_id, lease.item_id);
        assert_ne!(replacement_lease.claimant, lease.claimant);
        assert_ne!(replacement_lease.acquisition, lease.acquisition);
        assert!(replacement_lease.epoch > lease.epoch);

        let stale = authority
            .begin_dispatch(journal.as_ref(), &request, 1, thread_id, input_id, false)
            .await
            .expect_err("the old holder cannot authorize dispatch after takeover");
        assert!(matches!(stale, DurableError::Parked { scope: Some(scope), .. } if scope == RUN));
        let prior_head = u64::try_from(prefix.len()).expect("the checkpoint head");
        let stale = journal
            .control_transaction(move |mut tx| {
                let lease = lease.clone();
                Box::pin(async move {
                    advance_journal_head(&mut tx, &lease, RUN, prior_head, prior_head + 1).await
                })
            })
            .await
            .expect_err("the old holder cannot advance the journal after takeover");
        assert!(matches!(stale, DurableError::Parked { scope: Some(scope), .. } if scope == RUN));

        let lease = replacement_lease;
        let epoch = lease.epoch;
        let mut recovered_params = params;
        recovered_params["epoch"] = json!(epoch);
        let deliveries = Arc::new(AtomicUsize::new(0));
        let sink = deliveries.clone();
        let recorder = journal.clone();
        let observed = active.clone();
        let request_id = request.clone();
        let scripted_model = model.clone();
        let before_replacement = prefix.clone();
        let executor = tokio::runtime::Handle::current();
        let child = tokio::task::spawn_blocking(move || {
            let mut hosted = Some(hosted);
            run_renderer(epoch, move |call| executor.block_on(async {
                let current = &call["params"];
                let method = call["method"].as_str();
                if method == Some("hello") {
                    return Ok(json!({"protocol": 1, "host": "durare-hosted-replacement"}));
                }
                let (projection, steps) = hosted_journal::project(&recorder).await;
                if method == Some("fold") {
                    return fold(&projection, lease.epoch, current);
                }
                assert_eq!(current["journal"], RUN);
                assert_eq!(current["epoch"], lease.epoch);
                let head = projection.head();
                let mut host = ScriptedHost { entries: projection.entries().to_vec() };
                let (receipt, result) = match method {
                    Some("append") => {
                        host.answer(call)?;
                        ("replacement", None)
                    }
                    Some("turn") => {
                        let hosted = hosted.take().expect("only one replacement turn request");
                        assert_eq!(current, &recovered_params);
                        assert_eq!(projection.entries(), before_replacement.as_slice());
                        let step = hosted_journal::turn_input_step(&steps, &current["key"]);
                        let replacement = TurnAuthority::new(lease.clone(), RUN.into(), projection, current.clone())
                            .expect("replacement turn authority");
                        assert_eq!(replacement.request_id().expect("same logical turn request"), request_id);
                        assert_eq!(replacement.dispatch_state(recorder.as_ref()).await.expect("durable dispatch after replacement"), dispatch);
                        let (meter, decision) = budget.renderer_meter(&step, &atom, replacement.clone(), recorder.clone());
                        let refusal = meter.admit(Call {
                            index: 0,
                            model: "gpt-5".into(),
                            input_bound: None,
                            turn: true,
                            work: false,
                            longest: None,
                        }).await;
                        assert!(refusal.is_err(), "the replacement cannot reserve a second dispatch");
                        assert_eq!(decision.decline(), Some(TurnDecline::Existing));
                        let pending = recorder.ledger().attempts(RUN).await.expect("pending usage after replacement");
                        let [attempt] = pending.as_slice() else {
                            panic!("one original reservation after replacement: {pending:?}");
                        };
                        assert_eq!(attempt.request, request_id);
                        assert_eq!(attempt.attempt, 1);
                        assert_eq!(attempt.state, "reserved");
                        assert_eq!(attempt.reserved, original_reservation);
                        let still_active = observe_hosted_turn(&runtime, &observed.thread_id, &observed.input_id).await
                            .expect("inspect the same live hosted thread after replacement")
                            .expect("the original input still exists");
                        assert_eq!(still_active, observed);
                        assert_eq!(scripted_model.calls(), 2);
                        assert!(!hosted.is_finished());
                        gate.release();

                        let (output, report) = tokio::time::timeout(WAIT, hosted).await
                            .expect("bounded completion of the original hosted turn")
                            .expect("join original hosted turn")
                            .expect("complete original hosted turn");
                        assert_eq!(admitted.decline(), None);
                        assert_eq!(report.turns, 1);
                        assert_eq!(output, OUTPUT);
                        assert_eq!(report.thread_id, observed.thread_id);
                        assert_eq!(report.last_turn_id.as_deref(), Some(observed.turn_id.as_str()));
                        assert_eq!((report.input_tokens, report.output_tokens), (2, 2));
                        let final_turn = observe_hosted_turn(&runtime, &observed.thread_id, &observed.input_id).await
                            .expect("inspect completed hosted turn")
                            .expect("find the one original client message");
                        assert_eq!(final_turn.status, HostedTurnStatus::Completed);
                        assert_eq!(final_turn.turn_id, observed.turn_id);
                        let exact = ObservedTurn {
                            attempt: 1,
                            thread_id: final_turn.thread_id,
                            input_id: final_turn.input_id,
                            turn_id: final_turn.turn_id,
                        };
                        assert!(replacement.record_observed_turn(recorder.as_ref(), &request_id, &exact).await
                            .expect("record exact observed turn"));
                        assert_eq!(replacement.dispatch_state(recorder.as_ref()).await.expect("read reconciled handoff"),
                            Some(DispatchState::Observed(exact.clone())));

                        let commit = trees.commit(&worktree, "Recovered renderer checkpoint", &Signature::default())
                            .expect("commit the original tool change once");
                        assert_eq!(trees.repo().parents(&commit.commit).expect("checkpoint parent").as_slice(), std::slice::from_ref(&base));
                        assert_eq!(trees.repo().ref_target(&commit.reference).expect("checkpoint ref"), Some(commit.commit.clone()));
                        let entries = trees.repo().entries(&commit.commit).expect("check the committed tree");
                        let [marker] = entries.as_slice() else {
                            panic!("expected one committed tool marker: {entries:?}");
                        };
                        assert_eq!(marker.path, MARKER);
                        assert_eq!(trees.repo().blob_by_id(&marker.id).expect("read the committed marker"), MARKER_TEXT.as_bytes());
                        host.record(current, json!({"key": current["key"], "kind":"turn", "payload":{
                            "status": "completed", "threadId": exact.thread_id, "turnId": exact.turn_id,
                            "baseCommit": commit.base, "commit": commit.commit, "output": output,
                            "usage": {"inputTokens": 2, "outputTokens": 2},
                        }}));
                        ("hosted-turn", Some(json!({"status": "existing"})))
                    }
                    Some("propose") => {
                        let checkpoint = host.entries.iter().find(|entry| entry["kind"] == "turn")
                            .expect("commit before any effect proposal");
                        let commit = checkpoint["payload"]["commit"].clone();
                        assert_eq!(current["input"], json!({"commit": commit}));
                        assert_eq!(current["tool"], json!({"name": "fixture.record", "binding": "live-crash"}));
                        assert_eq!(sink.fetch_add(1, Ordering::SeqCst), 0, "one counted post-turn delivery");
                        host.record(current, json!({"key": current["key"], "kind":"proposal", "payload":{
                            "operationId": "record-commit", "tool": current["tool"],
                            "inputHash": format!("sha256:{:x}", Sha256::digest(current["input"].to_string())),
                        }}));
                        host.record(current, json!({"key": current["key"], "kind":"outcome", "payload":{
                            "outcomeId": "recorded-commit", "status": "done", "value": {"commit": commit},
                        }}));
                        ("fixture-effect", Some(json!({"status": "new", "stage": "done", "operationId": "record-commit"})))
                    }
                    Some("hold") => {
                        assert_eq!(current["held"], true);
                        assert!(host.entries.iter().any(|entry|
                            entry["kind"] == "outcome" && entry["key"] == current["key"]));
                        return Ok(json!({"stage": "done"}));
                    }
                    _ => return Err("the replacement renderer made an unexpected call"),
                };
                let entries = host.entries.split_off(usize::try_from(head).expect("journal head"));
                let committed = append(&recorder, &lease, receipt, call, head, entries).await;
                Ok(result.unwrap_or(committed))
            }))
        })
        .await
        .expect("join the replacement renderer");
        assert!(child.status.success(), "{}", child.stderr);
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "turn")
                .count(),
            1
        );
        assert_eq!(
            child
                .calls
                .iter()
                .filter(|call| call["method"] == "propose")
                .count(),
            1
        );
        let report = child.report.expect("replacement report");
        let (projection, ledger) = hosted_journal::reopen_finished(journal, &database).await;
        assert_eq!(&projection.entries()[..prefix.len()], prefix.as_slice());
        assert!(
            projection.entries()[prefix.len()..]
                .iter()
                .all(|entry| entry["epoch"] == epoch),
            "only the replacement epoch recorded new entries"
        );
        let turns: Vec<_> = projection
            .entries()
            .iter()
            .filter(|entry| entry["kind"] == "turn")
            .collect();
        let [only] = turns.as_slice() else {
            panic!("one durable completed turn: {turns:?}");
        };
        assert_eq!(only["key"], turn_key);
        assert_eq!(only["payload"]["threadId"], active.thread_id);
        assert_eq!(only["payload"]["turnId"], active.turn_id);
        let commit = &only["payload"]["commit"];
        assert_eq!(
            report,
            json!({"settled": {"status": "done", "output": {
            "turn": {"status": "done", "output": OUTPUT, "commit": commit},
            "delivered": {"status": "done", "value": {"commit": commit}},
        }}, "errors": [], "issues": [], "storeErrors": []})
        );
        let attempts = ledger
            .attempts(RUN)
            .await
            .expect("recover the original usage ticket");
        let [attempt] = attempts.as_slice() else {
            panic!("exactly one metered hosted turn: {attempts:?}");
        };
        assert_eq!(attempt.request, request);
        assert_eq!(attempt.attempt, 1);
        assert_eq!(attempt.state, "settled");
        assert_eq!(attempt.usage, Some((2, 2)));
        let requests = model.requests();
        assert_eq!(
            requests.len(),
            2,
            "one hosted turn with its tool and final response"
        );

        let before_replay = projection.entries().to_vec();
        let replay = tokio::task::spawn_blocking(move || {
            run_renderer(epoch, move |call| match call["method"].as_str() {
                Some("hello") => Ok(json!({"protocol": 1, "host": "durare-hosted-crash-replay"})),
                Some("fold") => fold(&projection, epoch, &call["params"]),
                _ => Err("a completed hosted turn only reads the journal on replay"),
            })
        })
        .await
        .expect("join the final fold-only renderer");
        assert!(replay.status.success(), "{}", replay.stderr);
        assert_eq!(replay.report, Some(report));
        let [hello, initial_fold, later @ ..] = replay.calls.as_slice() else {
            panic!("expected a fresh fold: {:?}", replay.calls);
        };
        assert_eq!(hello["method"], "hello");
        assert_eq!(initial_fold["method"], "fold");
        assert!(
            later.iter().all(|call| call["method"] == "fold"),
            "{:?}",
            replay.calls
        );
        assert_eq!(deliveries.load(Ordering::SeqCst), 1);
        assert_eq!(model.requests(), requests);
        assert_eq!(
            ledger
                .attempts(RUN)
                .await
                .expect("unchanged settled usage during replay"),
            attempts
        );
        let reader = Durare::sqlite(&database)
            .await
            .expect("read the final journal");
        let (after, _) = hosted_journal::project(&reader).await;
        assert_eq!(after.entries(), before_replay.as_slice());
        assert_eq!(after.snapshot_up_to(), Some(after.head()));
    });
}
