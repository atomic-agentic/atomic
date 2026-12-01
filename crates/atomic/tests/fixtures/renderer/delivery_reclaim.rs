// SPDX-License-Identifier: Apache-2.0

//! Native process recovery at the delivery intent and send boundaries.

#[path = "delivery_reclaim_worker.rs"]
mod delivery_reclaim_worker;

use super::{
    DeliverySeed, RUN, command, delivery_effect, gate,
    random_delivery::{
        Fixture, atomic, delivery_intents, install_timing_adapter, output, signal_cli, start,
    },
    seed_delivery_command, success,
};
use atomic_core::renderer_child::CHANNEL_MESSAGE_LIMIT;
use atomic_durable::{
    Database, DurableError, DurableRuntime, Durare, Param, StepRecord, release,
    renderer_journal::FoldPage,
};
use atomic_graph::{
    sqlite::SqliteStore,
    store::{Actor, Draft, GraphStore, Lease},
    transactional_claim,
};
use delivery_reclaim_worker::{
    LEASE_TTL, proposal_entry, renderer_projection, start_coordinator, start_dispatcher_coordinator,
};
use serde_json::{Value, json};
use std::fs;
use std::future::Future;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Child;

const CASE: &str = "delivery reclaim with original holder stopped";
const DISPATCHER_CASE: &str = "delivery dispatcher killed while the graph claim remains live";
const SEED_LIMIT: Duration = Duration::from_secs(135);
const WAIT: Duration = Duration::from_secs(30);

fn worker_command(root: &Path, role: &str) -> Command {
    let mut child = command(root, &std::env::current_exe().expect("test binary"));
    child
        .args([
            "--ignored",
            "--exact",
            "delivery_reclaim::delivery_reclaim_worker::native_delivery_reclaim_worker",
            "--nocapture",
        ])
        .env("ATOMIC_RECLAIM_ROOT", root)
        .env("ATOMIC_RECLAIM_ROLE", role);
    child
}

fn worker(root: &Path, role: &str, clock: u64) -> Child {
    let mut child = worker_command(root, role);
    child.env("ATOMIC_RECLAIM_CLOCK", clock.to_string());
    start(child)
}

fn provider_worker(root: &Path, role: &str, lease: &Lease) -> Child {
    let mut child = worker_command(root, role);
    child.env(
        "ATOMIC_DELIVERY_OWNER",
        serde_json::to_string(lease).expect("serialize original owner lease"),
    );
    start(child)
}

async fn wait_for<T, F, R>(stage: &str, mut attempt: F) -> T
where
    F: FnMut() -> R,
    R: Future<Output = Option<T>>,
{
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(result) = attempt().await {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{stage} timed out"))
}

async fn marker(root: &Path, role: &str, phase: &str) -> Value {
    let path = root.join(format!("reclaim-{role}-{phase}.json"));
    wait_for(phase, || async {
        match fs::read(&path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).expect("decode worker marker")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    })
    .await
}

async fn wait_stopped(pid: u32) {
    let status = format!("/proc/{pid}/status");
    wait_for("observe the OS process in SIGSTOP state", || async {
        fs::read_to_string(&status)
            .expect("the stopped process is alive")
            .lines()
            .any(|line| line.starts_with("State:") && line.split_whitespace().nth(1) == Some("T"))
            .then_some(())
    })
    .await;
}

fn lease(record: &Value) -> Lease {
    serde_json::from_value(record["lease"].clone()).expect("actual graph lease")
}

async fn lease_is_current(runtime: &Durare, lease: Lease) -> bool {
    runtime
        .read_transaction(move |mut tx| {
            let lease = lease.clone();
            Box::pin(async move {
                match transactional_claim::validate(&mut tx, &lease).await {
                    Ok(()) => Ok(true),
                    Err(DurableError::Parked {
                        scope: Some(item), ..
                    }) if item == lease.item_id => Ok(false),
                    Err(error) => Err(error),
                }
            })
        })
        .await
        .expect("read graph fence in the same database")
}

async fn committed_steps(runtime: &Durare) -> Vec<StepRecord> {
    runtime
        .steps(RUN)
        .await
        .expect("read the original durable journal")
        .into_iter()
        .filter(|step| step.completed_at.is_some())
        .collect()
}

fn assert_no_apply(dir: &Path) {
    assert!(
        !dir.join("wire-applies.ndjson").exists(),
        "an Apply request reached the provider"
    );
}

async fn seed_fixture(case: &str) -> (Fixture, String) {
    let (root, seed) = seed_delivery_command(DeliverySeed::Renderer);
    let fixture = Fixture(root);
    let root = &fixture.0;
    success(
        output(
            start(seed),
            case,
            "seed committed renderer proposal",
            SEED_LIMIT,
        )
        .await,
    );
    let id = fs::read_to_string(root.join("state-id")).expect("read the seeded project ID");
    (fixture, id)
}

fn graph_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("fixture time follows Unix epoch")
        .as_secs()
}

async fn create_graph_item(graph: &SqliteStore) {
    graph
        .create_item(
            Actor::agent("delivery-reclaim-fixture"),
            "seed-delivery-bead".into(),
            Draft::new(RUN, "Approved delivery reclaim"),
        )
        .await
        .expect("create a graph bead for the same run ID");
}

async fn approve_fixture(
    root: &Path,
    dir: &Path,
    runtime: &Durare,
    case: &str,
) -> (gate::Gate, Value) {
    let gate_id = gate::gate_id(RUN, delivery_effect::GATE_STEP);
    let opened = wait_for("open the delivery gate", || async {
        gate::find(runtime, &gate_id)
            .await
            .expect("read delivery gate")
    })
    .await;
    let proposal = runtime
        .own_run_record(RUN)
        .await
        .expect("read committed proposal")
        .expect("existing delivery journal");
    assert_eq!(opened.show, proposal.input["plan"]);
    assert!(opened.resolution.is_none());
    assert_eq!(renderer_projection(runtime).await.head(), 0);
    success(
        output(
            atomic(
                root,
                &[
                    "gates",
                    "approve",
                    &gate_id,
                    "--command-id",
                    "approve-delivery",
                ],
            ),
            case,
            "approve the original renderer proposal through the CLI",
            WAIT,
        )
        .await,
    );
    let approved = gate::find(runtime, &gate_id)
        .await
        .expect("read approved delivery gate")
        .expect("same delivery gate");
    assert!(
        approved
            .resolution
            .as_ref()
            .is_some_and(|resolution| resolution.approved()),
        "the operator's persisted decision must approve the proposal"
    );
    assert_eq!(approved.proposal, opened.proposal);
    install_timing_adapter(dir, "push");
    fs::remove_file(dir.join("interrupt-slot")).expect("only log provider wire traffic");
    (approved, proposal.input["rendererProposal"].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reclaimed_delivery_inspects_the_same_intent_and_fences_the_resumed_holder() {
    let (fixture, id) = seed_fixture(CASE).await;
    let root = &fixture.0;
    let private = root.join("state/private").join(&id);
    let dir = private.join("delivery");
    let project = format!("project/{id}");
    let clock = graph_time();
    let graph = SqliteStore::open(&private.join("atomic.db"), move || {
        UNIX_EPOCH + Duration::from_secs(clock)
    })
    .expect("open the delivery journal as a graph store");
    create_graph_item(&graph).await;
    let runtime = start_coordinator(root, &id).await;
    let (approved, captured_proposal) = approve_fixture(root, &dir, &runtime, CASE).await;

    let original = worker(root, "original", clock);
    let original_pid = original.id().expect("starting original OS process");
    let intent_marker = marker(root, "original", "intent").await;
    wait_stopped(original_pid).await;
    let old = lease(&intent_marker);
    assert_eq!(old.item_id, RUN);
    assert_eq!(old.epoch, 1);
    assert!(lease_is_current(&runtime, old.clone()).await);
    assert_eq!(intent_marker["run"], RUN);
    assert_eq!(intent_marker["gate"], approved.id);
    assert_eq!(captured_proposal["epoch"], old.epoch);
    let expected_proposal = proposal_entry(&captured_proposal, old.epoch);
    let original_projection = renderer_projection(&runtime).await;
    assert_eq!(original_projection.head(), 1);
    assert_eq!(
        original_projection.entries()[0]["payload"]["inputHash"],
        "sha256:9dd70385da463401dfc831aa7b8fdf96ce366d7707f3e243ab746c101c07d49b",
        "the committed push uses the renderer's canonical input hash"
    );
    assert_eq!(
        original_projection.entries(),
        std::slice::from_ref(&expected_proposal)
    );
    let intents = delivery_intents(&runtime).await;
    let [intent] = intents.as_slice() else {
        panic!("expected exactly one durable push intent: {intents:?}");
    };
    assert_eq!(intent_marker["key"], intent.key);
    assert_eq!(intent.gate, approved.id);
    assert_eq!(
        serde_json::from_str::<Value>(&intent.plan).expect("decode frozen plan"),
        approved.show
    );
    assert!(intent.receipt.is_none());
    assert_no_apply(&dir);
    assert!(!dir.join("wire-inspects.ndjson").exists());

    let replacement = worker(root, "replacement", clock + LEASE_TTL.as_secs() + 1);
    let replacement_pid = replacement.id().expect("starting replacement OS process");
    assert_ne!(original_pid, replacement_pid);
    let folded = marker(root, "replacement", "folded").await;
    wait_stopped(original_pid).await;
    let inspection = marker(root, "replacement", "inspection").await;
    success(output(replacement, CASE, "reap replacement", WAIT).await);
    let new = lease(&inspection);
    assert_eq!(new.item_id, old.item_id);
    assert_eq!(new.epoch, 2);
    assert_ne!(new.claimant, old.claimant);
    assert_ne!(new.acquisition, old.acquisition);
    assert_eq!(lease(&folded), new);
    assert_eq!(
        folded["fold"],
        json!({
            "journal": RUN, "epoch": new.epoch, "head": 1,
            "entries": [expected_proposal],
            "page": {"through": 1, "nextAfter": 1},
        })
    );
    assert!(lease_is_current(&runtime, new.clone()).await);
    assert!(!lease_is_current(&runtime, old.clone()).await);
    assert_eq!(inspection["run"], RUN);
    assert_eq!(inspection["gate"], approved.id);
    assert_eq!(inspection["key"], intent.key);
    assert_eq!(inspection["receipt"], Value::Null);

    let parked = wait_for("commit native delivery park", || async {
        release::waiting(&runtime)
            .await
            .expect("read persisted operator parks")
            .into_iter()
            .find(|park| park.run == RUN)
    })
    .await;
    assert_eq!(parked.id, format!("{RUN}:delivery:push:0"));
    assert_eq!(parked.project.as_deref(), Some(project.as_str()));
    assert!(parked.reason.contains("unknown effect outcome"));
    let projection = renderer_projection(&runtime).await;
    assert_eq!(projection.head(), 2);
    assert_eq!(
        projection.entries(),
        &[
            expected_proposal,
            json!({
                "journal": RUN, "epoch": new.epoch, "seq": 2, "kind": "outcome",
                "key": captured_proposal["key"],
                "payload": {
                    "status": "unknown", "outcomeId": intent.key,
                    "reason": "Effect delivery could not be confirmed",
                },
            })
        ]
    );
    let wire = fs::read_to_string(dir.join("wire-inspects.ndjson")).expect("read Inspect wire log");
    let inspections: Vec<Value> = wire
        .lines()
        .map(|line| serde_json::from_str(line).expect("decode Inspect wire entry"))
        .collect();
    let [inspect] = inspections.as_slice() else {
        panic!("expected a single reconciliation request: {inspections:?}");
    };
    assert_eq!(inspect["method"], "inspect");
    assert_eq!(inspect["slot"], "push");
    assert_eq!(inspect["key"], intent.key);
    assert_eq!(inspect["request"], approved.show["push"]);
    assert_no_apply(&dir);
    let provider: Value = serde_json::from_slice(
        &fs::read(dir.join("remote-state.json")).expect("read counting provider state"),
    )
    .expect("decode counting provider state");
    assert_eq!(provider["inspect_calls"], serde_json::json!({"push": 1}));
    assert_eq!(provider["apply_calls"], serde_json::json!({}));
    assert_eq!(provider["mutations"], serde_json::json!({}));
    assert_eq!(delivery_intents(&runtime).await, intents);
    let journal = committed_steps(&runtime).await;
    assert!(journal.iter().any(|step| {
        step.name == parked.step
            && step
                .output
                .as_ref()
                .is_some_and(|output| output["entries"][0]["entry"] == projection.entries()[1])
    }));
    wait_stopped(original_pid).await;

    signal_cli(original_pid, libc::SIGCONT);
    let denied = marker(root, "original", "denied").await;
    success(
        output(
            original,
            CASE,
            "reap original after stale fence refusal",
            WAIT,
        )
        .await,
    );
    assert_eq!(lease(&denied), old);
    assert_eq!(denied["code"], "stale-epoch");
    assert_eq!(denied["run"], RUN);
    assert_eq!(denied["gate"], approved.id);
    assert_eq!(denied["key"], intent.key);
    assert!(lease_is_current(&runtime, new).await);
    assert_eq!(delivery_intents(&runtime).await, intents);
    assert_eq!(committed_steps(&runtime).await, journal);
    let after_stale = renderer_projection(&runtime).await;
    assert_eq!(after_stale.head(), 2);
    assert_eq!(after_stale.entries(), projection.entries());
    assert_eq!(
        release::waiting(&runtime)
            .await
            .expect("read the persistent park"),
        [parked]
    );
    assert_eq!(
        fs::read_to_string(dir.join("wire-inspects.ndjson")).expect("read final provider log"),
        wire
    );
    assert_no_apply(&dir);
    runtime
        .shutdown(Duration::from_secs(3))
        .await
        .expect("stop parked runtime");
}

async fn lease_expiry(runtime: &Durare, lease: &Lease) -> i64 {
    let lease = lease.clone();
    runtime
        .read_transaction(move |mut tx| {
            let lease = lease.clone();
            Box::pin(async move {
                transactional_claim::validate(&mut tx, &lease).await?;
                tx.query_one(
                    "SELECT expires_at FROM atomic_graph_leases WHERE item_id=?",
                    &[Param::Text(lease.item_id)],
                )
                .await?
                .int("expires_at")
            })
        })
        .await
        .expect("read expiry of the exact current lease")
}

async fn journal_head(runtime: &Durare) -> i64 {
    runtime
        .read_transaction(|mut tx| {
            Box::pin(async move {
                tx.query_one(
                    "SELECT head FROM atomic_renderer_journal_heads WHERE run_id=?",
                    &[Param::Text(RUN.into())],
                )
                .await?
                .int("head")
            })
        })
        .await
        .expect("read the renderer's durable write cursor")
}

fn provider_calls(dir: &Path, method: &str) -> Vec<Value> {
    fs::read_to_string(dir.join(format!("wire-{method}.ndjson")))
        .expect("read counting provider wire log")
        .lines()
        .map(|line| serde_json::from_str(line).expect("decode provider request"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_delivery_dispatcher_is_reconciled_under_the_same_renewed_claim() {
    let (fixture, id) = seed_fixture(DISPATCHER_CASE).await;
    let root = &fixture.0;
    let private = root.join("state/private").join(&id);
    let database = private.join("atomic.db");
    let dir = private.join("delivery");
    let start = graph_time();
    let elapsed = Arc::new(AtomicU64::new(0));
    let clock = elapsed.clone();
    let graph = SqliteStore::open(&database, move || {
        UNIX_EPOCH + Duration::from_secs(start + clock.load(Ordering::Relaxed))
    })
    .expect("open the delivery graph with a controlled clock");
    create_graph_item(&graph).await;
    let owner = graph
        .claim(
            Actor::agent("live-graph-owner"),
            "live-graph-owner".into(),
            RUN.into(),
            LEASE_TTL,
        )
        .await
        .expect("claim the delivery item")
        .expect("initial owner");
    assert_eq!(owner.epoch, 1);

    let (runtime, rollback) = start_dispatcher_coordinator(root, &id, owner.clone()).await;
    let (approved, captured) = approve_fixture(root, &dir, &runtime, DISPATCHER_CASE).await;
    let first_expiry = lease_expiry(&runtime, &owner).await;
    let owner_pid = std::process::id();
    let mut dispatcher = provider_worker(root, "dispatcher", &owner);
    let dispatcher_pid = dispatcher.id().expect("independent dispatcher pid");
    assert_ne!(dispatcher_pid, owner_pid);
    let sent = marker(root, "dispatcher", "sent").await;
    wait_stopped(dispatcher_pid).await;
    assert_eq!(sent["pid"], dispatcher_pid);
    assert_eq!(lease(&sent), owner);
    assert_eq!(sent["run"], RUN);
    assert_eq!(sent["gate"], approved.id);
    let original = delivery_intents(&runtime).await;
    let [intent] = original.as_slice() else {
        panic!("expected one durable intent after provider send: {original:?}");
    };
    assert_eq!(sent["key"], intent.key);
    assert_eq!(intent.gate, approved.id);
    assert!(intent.receipt.is_none());
    let proposal = proposal_entry(&captured, owner.epoch);
    let prefix = renderer_projection(&runtime).await;
    assert_eq!(prefix.entries(), std::slice::from_ref(&proposal));
    let apply = json!({
        "version": 1, "method": "apply", "slot": "push", "key": intent.key,
        "request": approved.show["push"], "number": null,
    });
    assert_eq!(
        provider_calls(&dir, "applies").as_slice(),
        std::slice::from_ref(&apply)
    );
    assert!(!dir.join("wire-inspects.ndjson").exists());
    let state = || {
        serde_json::from_slice::<Value>(
            &fs::read(dir.join("remote-state.json")).expect("provider state"),
        )
        .expect("decode provider counters")
    };
    assert_eq!(state()["mutations"], json!({"push": 1}));

    elapsed.store(LEASE_TTL.as_secs() / 2, Ordering::Relaxed);
    graph
        .heartbeat(owner.clone(), LEASE_TTL)
        .await
        .expect("same owner renews while dispatcher is stopped");
    let renewed_expiry = lease_expiry(&runtime, &owner).await;
    assert!(renewed_expiry > first_expiry);
    wait_stopped(dispatcher_pid).await;

    dispatcher
        .start_kill()
        .expect("SIGKILL only the dispatcher");
    let crash = output(dispatcher, DISPATCHER_CASE, "reap dispatcher SIGKILL", WAIT).await;
    assert_eq!(crash.status.signal(), Some(libc::SIGKILL), "{crash:?}");
    assert_eq!(std::process::id(), owner_pid);
    assert_eq!(delivery_intents(&runtime).await, original);
    assert_eq!(
        renderer_projection(&runtime).await.entries(),
        prefix.entries()
    );

    let after_first_expiry = LEASE_TTL.as_secs() + 1;
    elapsed.store(after_first_expiry, Ordering::Relaxed);
    let now = i64::try_from((start + after_first_expiry) * 1_000).expect("clock in milliseconds");
    assert!(first_expiry < now && now < renewed_expiry);
    assert!(
        graph
            .claim(
                Actor::agent("would-be-replacement"),
                "would-be-replacement".into(),
                RUN.into(),
                LEASE_TTL,
            )
            .await
            .expect("competing claim after the original expiry")
            .is_none(),
        "heartbeat kept the original epoch authoritative"
    );
    graph
        .heartbeat(owner.clone(), LEASE_TTL)
        .await
        .expect("same owner renews again after dispatcher death");
    let final_expiry = lease_expiry(&runtime, &owner).await;
    assert!(final_expiry > renewed_expiry);

    let mut completion = std::pin::pin!(runtime.result::<()>(RUN));
    let (folded, observed) = tokio::select! {
        evidence = tokio::time::timeout(WAIT, async {
            let folded = marker(root, "inspector", "folded").await;
            let observed = marker(root, "inspector", "inspection").await;
            rollback.rolled_back.notified().await;
            (folded, observed)
        }) => evidence.expect("inspect and roll back the first settlement"),
        ended = &mut completion => panic!("delivery workflow ended before rollback observation: {ended:?}"),
    };
    assert_eq!(lease(&folded), owner);
    assert_eq!(folded["fold"]["entries"], json!([proposal]));
    assert_eq!(folded["fold"]["epoch"], owner.epoch);
    assert_ne!(observed["pid"], owner_pid);
    assert_eq!(lease(&observed), owner);
    assert_eq!(observed["key"], intent.key);
    assert_eq!(observed["gate"], approved.id);
    assert_eq!(observed["receipt"], approved.show["push"]);

    assert_eq!(delivery_intents(&runtime).await, original);
    assert_eq!(journal_head(&runtime).await, 1);
    assert_eq!(
        renderer_projection(&runtime).await.entries(),
        prefix.entries()
    );
    assert_eq!(
        provider_calls(&dir, "applies").as_slice(),
        std::slice::from_ref(&apply)
    );
    assert_eq!(provider_calls(&dir, "inspects").len(), 1);
    assert_eq!(state()["mutations"], json!({"push": 1}));
    rollback.observed.notify_one();

    tokio::time::timeout(WAIT, completion)
        .await
        .expect("the original workflow completes")
        .expect("reconcile, checkpoint and re-read the authoritative applied receipt");
    assert_eq!(lease_expiry(&runtime, &owner).await, final_expiry);
    assert!(
        release::waiting(&runtime)
            .await
            .expect("operator parks")
            .is_empty()
    );

    let expected = [
        proposal,
        json!({
            "journal": RUN, "epoch": owner.epoch, "seq": 2, "kind": "outcome",
            "key": captured["key"],
            "payload": {"status": "done", "outcomeId": intent.key, "value": approved.show["push"]},
        }),
    ];
    assert_eq!(renderer_projection(&runtime).await.entries(), &expected);
    assert_eq!(journal_head(&runtime).await, 2);
    let settled = delivery_intents(&runtime).await;
    let [applied] = settled.as_slice() else {
        panic!("reconciliation must settle the original intent: {settled:?}");
    };
    assert_eq!(applied.key, intent.key);
    assert_eq!(applied.plan, intent.plan);
    assert_eq!(applied.gate, intent.gate);
    let recorded: Value = serde_json::from_str(
        applied
            .receipt
            .as_deref()
            .expect("original intent is settled"),
    )
    .expect("decode the exact applied receipt");
    assert_eq!(recorded, approved.show["push"]);

    runtime
        .shutdown(Duration::from_secs(3))
        .await
        .expect("stop settled coordinator");
    let reopened = Durare::open(
        &Database::Sqlite(database),
        None,
        crate::LAYOUT_VERSION,
        &format!("project/{id}"),
    )
    .await
    .expect("reopen the same journal without launching the delivery workflow");
    let projection = renderer_projection(&reopened).await;
    let folded = projection
        .fold(
            owner.epoch,
            None,
            Some(FoldPage::default()),
            CHANNEL_MESSAGE_LIMIT,
        )
        .expect("fold the settled result from the reopened journal");
    assert_eq!(folded["entries"], json!(expected));
    assert_eq!(folded["head"], 2);
    assert_eq!(lease_expiry(&reopened, &owner).await, final_expiry);
    assert_eq!(delivery_intents(&reopened).await, settled);
    assert_eq!(provider_calls(&dir, "applies"), [apply]);
    assert_eq!(
        provider_calls(&dir, "inspects"),
        [json!({
            "version": 1, "method": "inspect", "slot": "push", "key": intent.key,
            "request": approved.show["push"], "number": null,
        })]
    );
    let state = state();
    assert_eq!(state["apply_calls"], json!({"push": 1}));
    assert_eq!(state["inspect_calls"], json!({"push": 1}));
    assert_eq!(state["mutations"], json!({"push": 1}));
}
