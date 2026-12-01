// SPDX-License-Identifier: Apache-2.0

//! Two OS processes hold successive graph epochs on one approved delivery.

#[path = "delivery_reclaim_worker.rs"]
mod delivery_reclaim_worker;

use super::{
    DeliverySeed, RUN, command, delivery_effect, gate,
    random_delivery::{
        Fixture, atomic, delivery_intents, install_timing_adapter, output, signal_cli, start,
    },
    seed_delivery_command, success,
};
use atomic_durable::{DurableError, DurableRuntime, Durare, StepRecord, release};
use atomic_graph::{
    sqlite::SqliteStore,
    store::{Actor, Draft, GraphStore, Lease},
    transactional_claim,
};
use delivery_reclaim_worker::{LEASE_TTL, proposal_entry, renderer_projection, start_coordinator};
use serde_json::{Value, json};
use std::fs;
use std::future::Future;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Child;

const CASE: &str = "delivery reclaim with original holder stopped";
const SEED_LIMIT: Duration = Duration::from_secs(135);
const WAIT: Duration = Duration::from_secs(30);

fn worker(root: &Path, role: &str, clock: u64) -> Child {
    let mut child = command(root, &std::env::current_exe().expect("test binary"));
    child
        .args([
            "--ignored",
            "--exact",
            "delivery_reclaim::delivery_reclaim_worker::native_delivery_reclaim_worker",
            "--nocapture",
        ])
        .env("ATOMIC_RECLAIM_ROOT", root)
        .env("ATOMIC_RECLAIM_ROLE", role)
        .env("ATOMIC_RECLAIM_CLOCK", clock.to_string());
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
    .unwrap_or_else(|_| panic!("{CASE}: {stage} timed out"))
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
    wait_for("observe original OS process in SIGSTOP state", || async {
        fs::read_to_string(&status)
            .expect("original holder is alive")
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reclaimed_delivery_inspects_the_same_intent_and_fences_the_resumed_holder() {
    let (root, seed) = seed_delivery_command(DeliverySeed::Renderer);
    let fixture = Fixture(root);
    let root = &fixture.0;
    success(
        output(
            start(seed),
            CASE,
            "seed committed renderer proposal",
            SEED_LIMIT,
        )
        .await,
    );
    let id = fs::read_to_string(root.join("state-id")).expect("read the seeded project ID");
    let private = root.join("state/private").join(&id);
    let dir = private.join("delivery");
    let project = format!("project/{id}");
    let clock = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("fixture time follows Unix epoch")
        .as_secs();
    let graph = SqliteStore::open(&private.join("atomic.db"), move || {
        UNIX_EPOCH + Duration::from_secs(clock)
    })
    .expect("open the delivery journal as a graph store");
    graph
        .create_item(
            Actor::agent("delivery-reclaim-fixture"),
            "seed-delivery-bead".into(),
            Draft::new(RUN, "Approved delivery reclaim"),
        )
        .await
        .expect("create a graph bead for the same run ID");

    let runtime = start_coordinator(root, &id).await;
    let gate_id = gate::gate_id(RUN, delivery_effect::GATE_STEP);
    let opened = wait_for("open the delivery gate", || async {
        gate::find(&runtime, &gate_id)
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
    assert_eq!(renderer_projection(&runtime).await.head(), 0);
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
            CASE,
            "approve the original renderer proposal through the CLI",
            WAIT,
        )
        .await,
    );
    let approved = gate::find(&runtime, &gate_id)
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
    install_timing_adapter(&dir, "push");
    fs::remove_file(dir.join("interrupt-slot")).expect("only log provider wire traffic");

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
    let captured_proposal = &proposal.input["rendererProposal"];
    assert_eq!(captured_proposal["epoch"], old.epoch);
    let expected_proposal = proposal_entry(captured_proposal, old.epoch);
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
        opened.show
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
