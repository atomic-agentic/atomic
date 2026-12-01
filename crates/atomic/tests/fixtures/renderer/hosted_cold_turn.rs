// SPDX-License-Identifier: Apache-2.0

//! Kill the process that owns both the native renderer relay and the retained
//! Codex host. The independent Durare journal remains available for reclaim.

use super::{
    CODEX_FIXTURE_JOURNAL as RUN, RENDERER_GRAPH, Scratch, ScriptedHost, hosted_journal, process,
};
use atomic_app::metering::RunBudget;
use atomic_core::{
    Sandbox,
    budget::{Budget, BudgetSettings, CallBound},
    codex::{CodexPaths, HostedTurnStatus, ModelEndpoint, PrivateState, StateGuard, TurnSpec},
    git::{Git, Signature},
    renderer_child::CHANNEL_MESSAGE_LIMIT,
    renderer_parent::Termination,
    runtime::{Artifacts, CodexRuntime},
    testing::{
        FakeModel, RecordedForkAnchor, Reply, gate_retained_dispatch,
        observe_retained_renderer_turn, on_codex_runtime_with, retained_renderer_records,
        run_retained_renderer_conversation, verify_reaped_renderer_interrupt,
    },
    usage::Metering,
    worktree::{Worktree, Worktrees},
};
use atomic_durable::{
    DurableError, DurableRuntime, Durare,
    renderer_journal::{FoldPage, Projection},
};
use atomic_exec::{Backend, LocalBackend};
use atomic_graph::{
    renderer_admission::{DispatchState, TurnAuthority, advance_journal_head},
    sqlite::SqliteStore,
    store::{Actor, GraphStore, Lease},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex, mpsc, oneshot};

const ENTRY: &str = "atomic-renderer:///codex-until.mjs";
const CASE: &str = "ATOMIC_TEST_COLD_RENDERER_ROOT";
const TRACKED: &str = "repair.txt";
const UNTRACKED: &str = "partial-untracked.txt";
const FIRST: &str = "Recorded the initial checkpoint, before the repair.";
const PARTIAL: &str = "partial second-turn transcript witness";
const COMPLETE: &str = "The fixture repair is complete.";
const FAILURE: &str = "fixture test failed: expected repair.txt to contain repaired";
const WAIT: Duration = Duration::from_secs(25);
const LIVE_HOLDER: &str = "live-holder.json";

#[derive(Serialize, Deserialize)]
struct FixtureConfig {
    root: PathBuf,
    original_lease: Lease,
    base: String,
    endpoint: String,
}

impl FixtureConfig {
    fn database(&self) -> PathBuf {
        self.root.join("journal.sqlite")
    }

    fn trees(&self) -> Worktrees {
        Worktrees::open_at(&self.root.join("base"), self.root.join("worktrees"))
            .expect("reopen the original fixture repository")
    }

    fn runtime(&self, cwd: &Path) -> CodexRuntime {
        CodexRuntime {
            paths: CodexPaths::with_helpers(
                env!("CARGO_BIN_EXE_atomic").into(),
                self.root.join("bin/codex-linux-sandbox"),
            ),
            codex_home: self.root.join("codex"),
            cwd: cwd.to_path_buf(),
            endpoint: ModelEndpoint {
                base_url: self.endpoint.clone(),
                model: "gpt-5".into(),
                api_key_env: None,
                sign_in: None,
            },
            defaults: Default::default(),
            artifacts: Artifacts::none(),
            meter: Metering::none(),
            guard: StateGuard::Deny(PrivateState {
                state_dir: self.root.join("state"),
                private: self.root.join("private"),
                also: vec![],
            }),
            caches: None,
            sessions: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct LiveHolder {
    pid: u32,
    lease: Lease,
    records: PathBuf,
    request: String,
    attempt: i64,
    thread_id: String,
    input_id: String,
    turn_id: String,
}

struct Holder(Child);

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ProviderGate(PathBuf);

impl Drop for ProviderGate {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, []);
    }
}

fn modules() -> Map<String, Value> {
    let graph: Value = serde_json::from_str(RENDERER_GRAPH).expect("captured graph");
    let mut modules = graph["modules"]
        .as_object()
        .expect("captured modules")
        .clone();
    modules.insert(ENTRY.into(), include_str!("codex_until.mjs").into());
    modules
}

async fn fold(projection: &Projection, epoch: i64, params: &Value) -> Value {
    assert_eq!(params["journal"], RUN);
    if params["after"].as_u64() == Some(projection.head()) && params["waitMs"].as_u64().is_some() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let page: FoldPage = serde_json::from_value(params["page"].clone()).expect("fold cursor");
    projection
        .fold(
            epoch,
            params["after"].as_u64(),
            Some(page),
            CHANNEL_MESSAGE_LIMIT,
        )
        .expect("serve the ordered Durare fold")
}

async fn renderer(
    epoch: i64,
    mut answer: impl AsyncFnMut(&Value) -> Option<Value>,
) -> Option<Value> {
    let mut child = process::spawn_graph(
        ENTRY,
        modules(),
        json!({"NODE_ENV":"production", "EPOCH":epoch.to_string()}),
    )
    .await
    .expect("start the native React child");
    let report = loop {
        let frame = child
            .reader
            .receive()
            .await
            .expect("renderer frame")
            .expect("renderer still alive");
        let call: Value = serde_json::from_str(&frame).expect("decode renderer frame");
        if let Some(report) = call.get("report") {
            break report.clone();
        }
        let Some(result) = answer(&call).await else {
            child.process.cancel();
            let exited = tokio::time::timeout(WAIT, child.process.wait())
                .await
                .expect("reap refused renderer in time")
                .expect("reap refused renderer");
            assert_eq!(exited.termination, Termination::Cancelled);
            return None;
        };
        child
            .writer
            .send(&json!({"id":call["id"],"result":result}))
            .await
            .expect("reply to native renderer");
    };
    let exited = child.process.wait().await.expect("reap native renderer");
    assert!(exited.status.success(), "{}", exited.stderr);
    Some(report)
}

fn entry_key(kind: &str, id: &str, retry: bool) -> Value {
    let mut leaf = json!({"name":kind,"id":id});
    if retry {
        leaf["attempt"] = json!(1);
    }
    json!([{"name":RUN},{"name":"coder"},leaf])
}

fn field(value: &Value, key: &str) -> String {
    value[key].as_str().expect("recorded identity").to_owned()
}

async fn request_identity(authority: &TurnAuthority, journal: &Durare) -> (i64, String, String) {
    let dispatch = authority
        .dispatch_state(journal)
        .await
        .expect("read the dispatched identity");
    match dispatch {
        Some(DispatchState::MayHaveSent {
            attempt,
            thread_id,
            input_id,
        }) => (attempt, thread_id, input_id),
        other => panic!("missing persisted hosted handoff: {other:?}"),
    }
}

struct Retry {
    anchor: RecordedForkAnchor,
    params: Value,
}

async fn serve(
    config: &FixtureConfig,
    journal: Arc<Durare>,
    lease: Lease,
    trees: &Worktrees,
    mut checkout: Worktree,
    retry: Option<Retry>,
    stale_model: Option<&FakeModel>,
) -> Option<Value> {
    let backend = Backend::connect(LocalBackend::in_dir(
        config.root.join(format!("scratch-{}", lease.epoch)),
    ))
    .expect("local execution backend");
    let mut runtime = config.runtime(&checkout.path);
    let observation_runtime = runtime.clone();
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
    .expect("resolved renderer budget");
    let atom = budget
        .atom(&Budget::default(), "gpt-5")
        .expect("resolved turn caps");
    let anchor = retry.as_ref().map(|retry| RecordedForkAnchor {
        thread_id: retry.anchor.thread_id.clone(),
        turn_id: retry.anchor.turn_id.clone(),
        input_id: retry.anchor.input_id.clone(),
    });
    let (commands, mut requests) = mpsc::channel::<(TurnSpec, Metering)>(1);
    let (completed, mut reports) = mpsc::unbounded_channel();
    let mut conversation = Some(tokio::spawn(async move {
        let (first, meter) = requests.recv().await.expect("the first authorized request");
        runtime.meter = meter;
        let requests = Arc::new(Mutex::new(requests));
        run_retained_renderer_conversation(
            &runtime,
            &backend,
            &first,
            anchor.as_ref(),
            move |output, report| {
                let sent = completed.send((output, report));
                let receiver = requests.clone();
                async move {
                    sent.ok()?;
                    receiver.lock().await.recv().await
                }
            },
        )
        .await
    }));
    let mut cause = None;
    let mut turns = 0;
    let final_report = renderer(lease.epoch, async |call: &Value| {
        let params = &call["params"];
        let (projection, steps) = hosted_journal::project(&journal).await;
        let head = projection.head();
        let mut host = ScriptedHost {
            entries: projection.entries().to_vec(),
        };
        Some(match call["method"].as_str() {
            Some("hello") => json!({"protocol":1,"host":"durare-cold-retry"}),
            Some("fold") => fold(&projection, lease.epoch, params).await,
            Some("append") => {
                host.answer(call)
                    .expect("append frozen author inputs and callbacks");
                let entries = host
                    .entries
                    .split_off(usize::try_from(head).expect("journal head"));
                let receipt = json!({"id":format!("cold:{}:{}",lease.epoch,call["id"])});
                hosted_journal::append(&journal, &lease, &receipt, head, entries).await
            }
            Some("read") => {
                assert_eq!(
                    *params,
                    json!({"journal":RUN,"connector":"named","name":"fixture.test","args":{}})
                );
                let changed =
                    fs::read_to_string(checkout.path.join(TRACKED)).expect("read check fixture");
                let value = if changed == "repaired\n" {
                    json!({"passed":true})
                } else {
                    json!({"passed":false,"failure":FAILURE})
                };
                json!({"connector":"named","value":value})
            }
            Some("turn") => {
                turns += 1;
                assert_eq!(params["journal"], RUN);
                assert_eq!(params["epoch"], lease.epoch);
                assert_eq!(params["agent"]["worktree"], "until-fixture");
                assert_eq!(params["agent"]["sandbox"], "workspace-write");
                if let Some(retry) = &retry {
                    assert_eq!(turns, 1);
                    assert_eq!(params["key"], entry_key("$turn", "2", true));
                    for field in ["agent", "input", "after", "reserveTokens"] {
                        assert_eq!(
                            params.get(field),
                            retry.params.get(field),
                            "retained retry {field}"
                        );
                    }
                } else if turns == 1 {
                    assert_eq!(params["key"], entry_key("$turn", "1", false));
                    assert!(params.get("after").is_none());
                } else {
                    assert_eq!(turns, 2);
                    assert_eq!(params["key"], entry_key("$turn", "2", false));
                    assert_eq!(params.get("after"), cause.as_ref());
                    fs::write(
                        config.root.join("stalled-request.json"),
                        serde_json::to_vec(params).expect("encode frozen second input"),
                    )
                    .expect("report the durable second request to the driver");
                }
                let step = hosted_journal::turn_input_step(&steps, &params["key"]);
                let authority =
                    TurnAuthority::new(lease.clone(), RUN.into(), projection, params.clone())
                        .expect("bind the actual frozen turn");
                let request = authority.request_id().expect("durable turn identity");
                let (meter, metered) =
                    budget.renderer_meter(&step, &atom, authority.clone(), journal.clone());
                let (meter, handling) = if stale_model.is_some() {
                    let (reached, witness) = oneshot::channel();
                    let (release, continue_grant) = oneshot::channel();
                    let meter = gate_retained_dispatch(meter, move |witness| async move {
                        reached
                            .send(witness)
                            .expect("publish the queued turn identity");
                        tokio::time::timeout(WAIT, continue_grant)
                            .await
                            .expect("the native reclaim completed during the held grant")
                            .expect("release the original graph check");
                    });
                    (meter, Some((witness, release)))
                } else {
                    (meter, None)
                };
                let spec = TurnSpec {
                    developer_instructions: Some(field(&params["agent"], "instructions")),
                    prompt: field(params, "input"),
                    sandbox: Sandbox::WorkspaceWrite,
                    ..TurnSpec::default()
                };
                commands
                    .send((spec, meter))
                    .await
                    .expect("send the authorized turn to the retained host");
                if let Some((witness, release)) = handling {
                    let witness = tokio::time::timeout(WAIT, witness)
                        .await
                        .expect("Codex dequeues the managed turn before reclaim")
                        .expect("held real grant");
                    assert_eq!(witness.request, request);
                    assert_eq!(
                        request_identity(&authority, &journal).await,
                        (
                            witness.attempt,
                            witness.thread_id.clone(),
                            witness.input_id.clone()
                        )
                    );
                    let anchor = &retry
                        .as_ref()
                        .expect("the holder has a recovered fork")
                        .anchor;
                    assert_ne!(witness.thread_id, anchor.thread_id);
                    assert!(!conversation.as_ref().expect("old host task").is_finished());
                    let model = stale_model.expect("the stale case has a counting provider");
                    let provider_requests = model.requests();
                    assert_eq!(
                        provider_requests.len(),
                        4,
                        "the pending turn never reached the model"
                    );
                    let attempts = journal
                        .ledger()
                        .attempts(RUN)
                        .await
                        .expect("reserved attempts");
                    let pending = attempts
                        .iter()
                        .find(|row| {
                            row.request == witness.request && row.attempt == witness.attempt
                        })
                        .expect("the queued retry has its exact reservation");
                    assert_eq!(pending.state, "reserved");
                    assert_eq!(pending.usage, None);
                    let (before, _) = hosted_journal::project(&journal).await;

                    let graph = SqliteStore::open(&config.database(), || {
                        SystemTime::now() + Duration::from_secs(242)
                    })
                    .expect("open the same graph beyond the recovered holder's expiry");
                    let replacement = tokio::time::timeout(
                        WAIT,
                        graph.claim(
                            Actor::agent("after-queued"),
                            "after-queued".into(),
                            RUN.into(),
                            Duration::from_secs(120),
                        ),
                    )
                    .await
                    .expect("reclaim while the original grant is held")
                    .expect("reclaim the bead with the old private request outstanding")
                    .expect("take over the old graph claim");
                    assert_eq!(replacement.epoch, lease.epoch + 1);
                    assert_ne!(replacement.acquisition, lease.acquisition);
                    let mut old = conversation.take().expect("old host task");
                    assert!(
                        !old.is_finished(),
                        "the original managed request is still live"
                    );
                    release
                        .send(())
                        .expect("let the original request execute its actual grant");
                    let refused = match tokio::time::timeout(WAIT, &mut old).await {
                        Ok(result) => result.expect("join the still-live old host"),
                        Err(_) => {
                            old.abort();
                            panic!("the original managed connection did not receive its reply");
                        }
                    }
                    .expect_err("the stale request must be refused");
                    assert!(
                        format!("{refused:#}").contains("was taken over"),
                        "{refused:#}"
                    );
                    // The live fork already validated its inherited prefix before enqueue.
                    // Once closed, Codex must still report that its first input never materialized.
                    let unmaterialized = observe_retained_renderer_turn(
                        &observation_runtime,
                        &witness.thread_id,
                        &witness.input_id,
                    )
                    .await
                    .expect_err("denial must leave the recovered fork unmaterialized");
                    let read_error = format!("{unmaterialized:#}");
                    let (_, response) = read_error
                        .rsplit_once("thread/read failed: ")
                        .expect("thread/read returned an RPC error");
                    let response: Value =
                        serde_json::from_str(response).expect("read the RPC error");
                    assert_eq!(response["code"], -32600);
                    assert_eq!(
                        response["message"],
                        format!(
                            "thread {} is not materialized yet; includeTurns is unavailable before first user message",
                            witness.thread_id
                        )
                    );
                    let inherited = observe_retained_renderer_turn(
                        &observation_runtime,
                        &anchor.thread_id,
                        &anchor.input_id,
                    )
                    .await
                    .expect("read the original retained checkpoint after the refusal")
                    .expect("the source checkpoint remains recorded");
                    assert_eq!(inherited.status, HostedTurnStatus::Completed);
                    assert_eq!(inherited.turn_id, anchor.turn_id);
                    assert_eq!(model.requests(), provider_requests);
                    assert_eq!(
                        fs::read_to_string(checkout.path.join(TRACKED)).expect("restored file"),
                        "first complete\n"
                    );
                    assert!(!checkout.path.join(UNTRACKED).exists());
                    let (after, _) = hosted_journal::project(&journal).await;
                    assert_eq!(after.entries(), before.entries());
                    let mut current = params.clone();
                    current["epoch"] = json!(replacement.epoch);
                    let replacement_authority =
                        TurnAuthority::new(replacement, RUN.into(), after, current)
                            .expect("inspect the same frozen request from the current claim");
                    assert_eq!(
                        request_identity(&replacement_authority, &journal).await,
                        (witness.attempt, witness.thread_id, witness.input_id)
                    );
                    let settled = journal
                        .ledger()
                        .attempts(RUN)
                        .await
                        .expect("verify paid attempts");
                    assert_eq!(
                        settled.len(),
                        attempts.len(),
                        "no second attempt was acquired"
                    );
                    let retained = settled
                        .iter()
                        .find(|row| row.request == request && row.attempt == pending.attempt)
                        .expect("the exact possible-send attempt remains");
                    assert_eq!(retained.reserved, pending.reserved);
                    assert_eq!(retained.usage, None);
                    assert!(retained.charged.tokens >= pending.charged.tokens);
                    assert_ne!(retained.state, "released");
                    return None;
                }
                if retry.is_none() && turns == 2 {
                    observe_before_kill(config, &journal, &lease, &authority, &observation_runtime)
                        .await;
                }
                let (output, report) = tokio::time::timeout(WAIT, reports.recv())
                    .await
                    .expect("hosted turn deadline")
                    .expect("hosted turn result");
                assert_eq!(metered.decline(), None);
                assert_eq!(output, if retry.is_some() { COMPLETE } else { FIRST });
                let turn_id = report
                    .last_turn_id
                    .expect("completed hosted turn identifier");
                let (attempt, thread, input_id) = request_identity(&authority, &journal).await;
                assert_eq!(thread, report.thread_id);
                let rows = journal
                    .ledger()
                    .attempts(RUN)
                    .await
                    .expect("provider charge");
                let usage = rows
                    .iter()
                    .find(|row| row.request == request && row.attempt == attempt)
                    .expect("the exact attempt");
                assert_eq!(usage.state, "settled");
                let (input, out) = usage.usage.expect("reported provider usage");
                assert_eq!((input, out), (2, 2));
                let commit = trees
                    .commit(&checkout, "Checkpoint renderer turn", &Signature::default())
                    .expect("commit only the completed worktree");
                assert_eq!(
                    trees
                        .repo()
                        .parents(&commit.commit)
                        .expect("committed ancestry")
                        .as_slice(),
                    std::slice::from_ref(&commit.base)
                );
                host.record(
                    params,
                    json!({"key":params["key"],"kind":"turn","payload":{
                        "status":"completed","threadId":thread,"turnId":turn_id,"inputId":input_id,
                        "baseCommit":commit.base,"commit":commit.commit,"output":output,
                        "usage":{"inputTokens":input,"outputTokens":out}
                    }}),
                );
                cause = Some(json!({"threadId":thread,"turnId":turn_id,"commit":commit.commit}));
                checkout.base = commit.commit;
                let entries = host
                    .entries
                    .split_off(usize::try_from(head).expect("journal head"));
                let receipt = json!({"id":format!("cold:{}:{}",lease.epoch,call["id"])});
                hosted_journal::append(&journal, &lease, &receipt, head, entries).await;
                json!({"status":"started"})
            }
            _ => panic!("unexpected cold fixture call: {call}"),
        })
    })
    .await;
    assert!(
        retry.is_some(),
        "the original holder should be killed with its second turn active"
    );
    assert_eq!(turns, 1);
    drop(commands);
    if let Some(conversation) = conversation {
        conversation
            .await
            .expect("join replacement Codex conversation")
            .expect("run the host-owned retained conversation");
    }
    final_report
}

async fn observe_before_kill(
    config: &FixtureConfig,
    journal: &Durare,
    lease: &Lease,
    authority: &TurnAuthority,
    runtime: &CodexRuntime,
) {
    tokio::time::timeout(WAIT, async {
        while !config.root.join("observe-interrupted").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("driver witnessed the actual partial tool and the blocked provider");
    let (attempt, thread, input) = request_identity(authority, journal).await;
    let observed = observe_retained_renderer_turn(runtime, &thread, &input)
        .await
        .expect("observe the exact persisted input before SIGKILL")
        .expect("the live retained host knows its second dispatched input");
    assert_eq!(observed.status, HostedTurnStatus::InProgress);
    assert_eq!(observed.thread_id, thread);
    assert_eq!(observed.input_id, input);
    let live = LiveHolder {
        pid: std::process::id(),
        lease: lease.clone(),
        records: retained_renderer_records(runtime).expect("canonical live retained records"),
        request: authority.request_id().expect("exact live submission key"),
        attempt,
        thread_id: observed.thread_id,
        input_id: observed.input_id,
        turn_id: observed.turn_id,
    };
    let target = config.root.join(LIVE_HOLDER);
    let temp = target.with_extension("tmp");
    fs::write(
        &temp,
        serde_json::to_vec(&live).expect("encode the live holder observation"),
    )
    .expect("write the complete holder observation");
    fs::rename(temp, target)
        .expect("publish the live observation before the driver kills the host");
}

#[test]
#[ignore = "subprocess holding the actual retained Atomic and Codex host"]
fn cold_host_holder() {
    on_codex_runtime_with(|| async {
        let root = PathBuf::from(std::env::var_os(CASE).expect("cold fixture root"));
        let config: FixtureConfig =
            serde_json::from_slice(&fs::read(root.join("fixture.json")).expect("fixture config"))
                .expect("decode fixture config");
        let journal = Arc::new(
            Durare::sqlite(&config.database())
                .await
                .expect("open the host's separate journal connection"),
        );
        let trees = config.trees();
        let checkout = trees
            .prepare(RUN, "before-kill", &config.base)
            .expect("original worktree");
        let _ = serve(
            &config,
            journal,
            config.original_lease.clone(),
            &trees,
            checkout,
            None,
            None,
        )
        .await;
    });
}

fn tool(command: String) -> Reply {
    Reply::Tool {
        name: "exec_command".into(),
        arguments: json!({"cmd":command,"yield_time_ms":20000}),
    }
}

fn checked_file(trees: &Worktrees, commit: &str, expected: &str) {
    let entries = trees
        .repo()
        .entries(commit)
        .expect("read the committed fixture tree");
    let [entry] = entries.as_slice() else {
        panic!("expected one committed file: {entries:?}")
    };
    assert_eq!(entry.path, TRACKED);
    assert_eq!(
        trees
            .repo()
            .blob_by_id(&entry.id)
            .expect("read the committed blob"),
        expected.as_bytes()
    );
}

pub(super) fn run() {
    run_case(false);
}

// needs_sandbox
#[test]
fn a_reclaimed_managed_turn_is_refused_before_mutating_the_recovered_fork() {
    super::support::require_sandbox();
    run_case(true);
}

fn run_case(stale: bool) {
    on_codex_runtime_with(move || async move {
        let scratch = Scratch(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "atomic-cold-renderer-{:016x}",
            getrandom::u64().expect("fixture directory nonce")
        )));
        fs::create_dir(&scratch.0).expect("create isolated fixture root");
        let root = fs::canonicalize(&scratch.0).expect("resolved fixture root");
        for dir in ["bin", "state", "private", "codex"] {
            let path = root.join(dir);
            fs::create_dir(&path).expect("create fixture directory");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("restrict fixture directory");
        }
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_atomic"),
            root.join("bin/codex-linux-sandbox"),
        )
        .expect("install the fixture's real sandbox launcher");
        let (trees, base) = super::hosted_until::fixture_worktrees(&root, &[(TRACKED, "base\n")]);
        let gate = ProviderGate(root.join("provider-release"));
        let model = FakeModel::start(vec![
            tool(format!("printf 'first complete\\n' > '{TRACKED}'")),
            Reply::Text(FIRST.into()),
            tool(format!("printf 'partial edit\\n' > '{TRACKED}' && printf 'speculative file\\n' > '{UNTRACKED}' && printf '{PARTIAL}\\n'")),
            Reply::Gated {file:gate.0.clone(),reply:Box::new(Reply::Text("the killed provider must not finish".into()))},
            tool(format!("test \"$(cat '{TRACKED}')\" = 'first complete' && test ! -e '{UNTRACKED}' && printf 'repaired\\n' > '{TRACKED}'")),
            Reply::Text(COMPLETE.into()),
        ]).await.expect("the scripted Codex endpoint");
        let (journal, original_lease) =
            hosted_journal::start(&root.join("journal.sqlite"), None).await;
        let config = FixtureConfig {
            root,
            original_lease,
            base,
            endpoint: model.base_url(),
        };
        fs::write(
            config.root.join("fixture.json"),
            serde_json::to_vec(&config).expect("fixture config"),
        )
        .expect("write holder arguments");
        let mut holder = Holder(
            Command::new(std::env::current_exe().expect("native test binary"))
                .args([
                    "--ignored",
                    "--exact",
                    "hosted_cold_turn::cold_host_holder",
                    "--nocapture",
                ])
                .env(CASE, &config.root)
                .env_remove("ATOMIC_FAILPOINT")
                .env_remove("ATOMIC_FAILPOINT_LOG")
                .env_remove("ATOMIC_FAILPOINT_PANIC")
                .stdin(Stdio::null())
                .spawn()
                .expect("launch the Atomic process owning Codex"),
        );
        tokio::time::timeout(WAIT, async {
            while model.calls() < 4 {
                assert!(
                    holder
                        .0
                        .try_wait()
                        .expect("inspect the original host")
                        .is_none(),
                    "holder exited before its gated response"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Codex returned from its partial tool and is waiting for the next response");
        assert_eq!(model.calls(), 4);
        assert!(!gate.0.exists());
        let dirty = trees.path(RUN, "before-kill");
        assert_eq!(
            fs::read_to_string(dirty.join(TRACKED)).expect("partial tracked file"),
            "partial edit\n"
        );
        assert_eq!(
            fs::read_to_string(dirty.join(UNTRACKED)).expect("partial untracked file"),
            "speculative file\n"
        );
        let requests = model.requests();
        let partial_context = requests[3]["input"]
            .as_array()
            .expect("the held request has a transcript");
        assert!(
            partial_context
                .iter()
                .any(|item| item["type"] == "function_call_output"
                    && item["output"].to_string().contains(PARTIAL)),
            "the held request contains the completed speculative tool result"
        );
        fs::write(config.root.join("observe-interrupted"), [])
            .expect("ask the live host to verify its retained input");
        let live: LiveHolder = tokio::time::timeout(WAIT, async {
            loop {
                match fs::read(config.root.join(LIVE_HOLDER)) {
                    Ok(bytes) => {
                        break serde_json::from_slice(&bytes)
                            .expect("decode the complete live observation");
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => panic!("read the live observation: {error}"),
                }
                assert!(
                    holder
                        .0
                        .try_wait()
                        .expect("original holder state")
                        .is_none()
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the original host observed the exact persisted InProgress turn");
        assert_eq!(
            live.pid,
            holder.0.id(),
            "observation is from the spawned host"
        );
        assert_eq!(
            live.lease, config.original_lease,
            "observation belongs to the original full graph lease"
        );
        assert_eq!(
            live.records,
            retained_renderer_records(&config.runtime(&config.root))
                .expect("canonical original retained records")
        );
        let params: Value = serde_json::from_slice(
            &fs::read(config.root.join("stalled-request.json"))
                .expect("renderer requested the interrupted turn"),
        )
        .expect("decode original renderer request");
        let (projection, _) = hosted_journal::project(&journal).await;
        let mut prefix = projection.entries().to_vec();
        let completed: Vec<_> = prefix
            .iter()
            .filter(|entry| entry["kind"] == "turn")
            .collect();
        let [first] = completed.as_slice() else {
            panic!("only the first turn was checkpointed: {completed:?}")
        };
        assert_eq!(first["key"], entry_key("$turn", "1", false));
        let first = first["payload"].clone();
        assert_eq!(first["baseCommit"], config.base);
        assert_eq!(first["output"], FIRST);
        let checkpoint = field(&first, "commit");
        checked_file(&trees, &checkpoint, "first complete\n");
        assert_eq!(
            params["after"],
            json!({"threadId":first["threadId"],"turnId":first["turnId"],"commit":checkpoint})
        );
        let stored_input = prefix
            .iter()
            .find(|entry| entry["key"] == entry_key("$input", "2", false))
            .expect("the second author input is durable");
        assert_eq!(stored_input["payload"]["value"]["input"], params["input"]);
        assert!(
            params["input"]
                .as_str()
                .expect("frozen authored prompt")
                .contains(FAILURE)
        );
        let original =
            TurnAuthority::new(live.lease.clone(), RUN.into(), projection, params.clone())
                .expect("original dispatch authority");
        let previous_request = original.request_id().expect("original second-turn request");
        let (attempt, thread_id, input_id) = request_identity(&original, &journal).await;
        assert_eq!(previous_request, live.request);
        assert_eq!(attempt, live.attempt);
        assert_eq!(thread_id, live.thread_id);
        assert_eq!(input_id, live.input_id);
        assert_eq!(attempt, 1);
        assert_eq!(thread_id, first["threadId"]);
        assert_ne!(input_id, first["inputId"]);
        let pending = tokio::time::timeout(WAIT, async {
            let ledger = journal.ledger();
            loop {
                let row = ledger
                    .attempts(RUN)
                    .await
                    .expect("read original reservations and settled usage")
                    .into_iter()
                    .find(|row| row.request == previous_request && row.attempt == attempt)
                    .expect("the dispatched attempt has a usage admission");
                assert_eq!(row.state, "reserved");
                if row.usage == Some((1, 1)) {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the exact interrupted attempt recorded its first response before SIGKILL");
        assert!(pending.charged.tokens > 0);

        assert!(
            holder
                .0
                .try_wait()
                .expect("original holder state")
                .is_none()
        );
        holder
            .0
            .kill()
            .expect("SIGKILL the real Atomic and Codex host");
        assert_eq!(
            holder.0.wait().expect("reap the original host").signal(),
            Some(libc::SIGKILL)
        );
        let graph = SqliteStore::open(&config.database(), || {
            SystemTime::now() + Duration::from_secs(121)
        })
        .expect("open the same graph using the advanced fixture clock");
        let lease = graph
            .claim(
                Actor::agent("replacement"),
                "replacement".into(),
                RUN.into(),
                Duration::from_secs(120),
            )
            .await
            .expect("claim the same bead after expiry")
            .expect("new graph lease");
        assert_eq!(lease.epoch, live.lease.epoch + 1);
        let (projection, _) = hosted_journal::project(&journal).await;
        assert_eq!(projection.entries(), prefix.as_slice());
        let head = projection.head();
        let former_lease = live.lease.clone();
        let refused = journal
            .control_transaction(move |mut tx| {
                let former_lease = former_lease.clone();
                Box::pin(async move {
                    advance_journal_head(&mut tx, &former_lease, RUN, head, head + 1).await
                })
            })
            .await;
        assert!(
            matches!(refused, Err(DurableError::Parked { .. })),
            "the old holder must fail the append fence: {refused:?}"
        );
        let checkout = trees
            .prepare(RUN, "after-kill", &checkpoint)
            .expect("prepare clean checkout at the recorded first commit");
        assert_ne!(checkout.path, dirty);
        assert_eq!(
            fs::read_to_string(checkout.path.join(TRACKED)).expect("read restored tracked file"),
            "first complete\n"
        );
        assert!(!checkout.path.join(UNTRACKED).exists());
        let git = Git::find().expect("git");
        let status = Command::new(git.program())
            .current_dir(&checkout.path)
            .args(["status", "--porcelain=v1", "--untracked-files=all"])
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("inspect fresh checkout");
        assert!(
            status.status.success() && status.stdout.is_empty(),
            "{status:?}"
        );
        let runtime = config.runtime(&checkout.path);
        assert_eq!(
            retained_renderer_records(&runtime).expect("canonical replacement retained records"),
            live.records,
            "cold observation must use the original holder's private Codex records"
        );
        let anchor = RecordedForkAnchor {
            thread_id: field(&first, "threadId"),
            turn_id: field(&first, "turnId"),
            input_id: field(&first, "inputId"),
        };
        let previous =
            observe_retained_renderer_turn(&runtime, &anchor.thread_id, &anchor.input_id)
                .await
                .expect("cold-inspect the first input")
                .expect("read the retained completed first input");
        assert_eq!(previous.status, HostedTurnStatus::Completed);
        assert_eq!(previous.turn_id, anchor.turn_id);
        let proof = verify_reaped_renderer_interrupt(
            &runtime,
            &mut holder.0,
            &live.thread_id,
            &live.input_id,
        )
        .await
        .expect("verify the interrupted exact input from the killed host's private store");
        assert_eq!(proof.thread_id(), live.thread_id);
        assert_eq!(proof.input_id(), live.input_id);
        assert_eq!(
            proof.turn_id(),
            live.turn_id,
            "cold proof must identify the same turn observed live before SIGKILL"
        );
        assert_eq!(
            model.calls(),
            4,
            "cold observation must not rerun the model"
        );
        let mut current = params.clone();
        current["epoch"] = json!(lease.epoch);
        let recovery = TurnAuthority::new(lease.clone(), RUN.into(), projection, current)
            .expect("bind original frozen input under the new lease");
        assert_eq!(
            recovery.request_id().expect("same original request"),
            previous_request
        );
        let outcome = recovery
            .retire_interrupted(journal.as_ref(), &live.lease, live.attempt, &proof)
            .await
            .expect("retire only the verified dead dispatch under the new graph lease")
            .expect("canonical interrupted turn record");
        assert_eq!(outcome["key"], entry_key("$turn", "2", false));
        assert_eq!(outcome["payload"]["status"], "interrupted");
        assert_eq!(outcome["payload"]["threadId"], thread_id);
        assert_eq!(outcome["payload"]["turnId"], live.turn_id);
        assert_eq!(outcome["payload"]["commit"], checkpoint);
        let mut host = ScriptedHost {
            entries: prefix.clone(),
        };
        let outcome = host.record(&json!({"journal":RUN,"epoch":lease.epoch}), outcome);
        hosted_journal::append(
            &journal,
            &lease,
            &json!({"id":"cold:verified-interrupted"}),
            head,
            vec![outcome.clone()],
        )
        .await;
        prefix.push(outcome);

        let report = serve(
            &config,
            journal.clone(),
            lease.clone(),
            &trees,
            checkout,
            Some(Retry { anchor, params }),
            stale.then_some(&model),
        )
        .await;
        if stale {
            assert!(report.is_none(), "the stale renderer cannot settle");
            return;
        }
        let report = report.expect("the current renderer settles normally");
        let database = config.database();
        let (projection, ledger) = hosted_journal::reopen_finished(journal, &database).await;
        assert!(projection.entries().starts_with(&prefix));
        let turns: Vec<_> = projection
            .entries()
            .iter()
            .filter(|entry| entry["kind"] == "turn")
            .collect();
        let [first, interrupted, retried] = turns.as_slice() else {
            panic!("expected two results and one interrupted turn: {turns:?}")
        };
        assert_eq!(first["key"], entry_key("$turn", "1", false));
        assert_eq!(interrupted["key"], entry_key("$turn", "2", false));
        assert_eq!(retried["key"], entry_key("$turn", "2", true));
        assert_eq!(retried["epoch"], lease.epoch);
        let retry = &retried["payload"];
        assert_ne!(retry["threadId"], thread_id);
        assert_ne!(retry["inputId"], input_id);
        assert_eq!(retry["baseCommit"], checkpoint);
        assert_eq!(retry["output"], COMPLETE);
        let final_commit = field(retry, "commit");
        assert_eq!(
            trees
                .repo()
                .parents(&final_commit)
                .expect("retry commit ancestry"),
            [checkpoint]
        );
        checked_file(&trees, &final_commit, "repaired\n");
        let charged = ledger
            .attempts(RUN)
            .await
            .expect("after-retry usage journal");
        assert_eq!(charged.len(), 3);
        let retired = charged
            .iter()
            .find(|entry| entry.request == previous_request)
            .expect("old charge remained journaled");
        assert_eq!(retired.attempt, pending.attempt);
        assert_eq!(retired.reserved, pending.reserved);
        assert_eq!(retired.usage, pending.usage);
        assert!(
            retired.charged.tokens >= pending.charged.tokens,
            "interrupted usage was not refunded"
        );
        assert_ne!(retired.state, "released");
        assert_eq!(model.calls(), 6);
        let calls = model.requests();
        let retry_input = calls[4]["input"].to_string();
        assert!(
            retry_input.contains(FIRST) && retry_input.contains(FAILURE),
            "retry must include the completed history and frozen feedback"
        );
        assert!(
            !retry_input.contains(PARTIAL) && !retry_input.contains(UNTRACKED),
            "retry must omit the old speculative tool and output"
        );
        assert_eq!(report["callbacks"], 1, "{report}");
        let result = json!({"status":"done","output":COMPLETE,"commit":final_commit});
        assert_eq!(report["settled"], json!({"status":"done","output":result}));
        let layout: Value = serde_json::from_str(
            report["rendered"]
                .as_str()
                .expect("committed native layout"),
        )
        .expect("decode the committed layout");
        assert_eq!(layout, result);
        for field in ["errors", "issues", "storeErrors"] {
            assert_eq!(report[field], json!([]));
        }
        let reader = Durare::sqlite(&database)
            .await
            .expect("reopen the finished native journal for replay");
        let steps = reader
            .steps(RUN)
            .await
            .expect("read terminal journal checkpoints");
        let replay = replay(&projection, lease.epoch).await;
        let mut expected = report;
        expected["callbacks"] = json!(0);
        assert_eq!(replay, expected);
        assert_eq!(
            reader.steps(RUN).await.expect("journal after replay"),
            steps
        );
        assert_eq!(
            ledger.attempts(RUN).await.expect("ledger after replay"),
            charged
        );
        assert_eq!(model.requests(), calls, "replay sent no provider requests");
    });
}

async fn replay(projection: &Projection, epoch: i64) -> Value {
    renderer(epoch, async |call: &Value| {
        Some(match call["method"].as_str() {
            Some("hello") => json!({"protocol":1,"host":"cold-turn-replay"}),
            Some("fold") => fold(projection, epoch, &call["params"]).await,
            _ => panic!("completed renderer replay attempted live work: {call}"),
        })
    })
    .await
    .expect("pure replay reaches a layout")
}
