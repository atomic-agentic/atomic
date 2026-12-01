// SPDX-License-Identifier: Apache-2.0

//! Two native graph workers share the original delivery workflow's live
//! context. The socket carries the ephemeral admission, separate from the
//! Durare checkpoints that retain the intent and park.

use crate::{LAYOUT_VERSION, OWNER, RUN, project, renderer_push_request};
use atomic_app::delivery_evidence::{DeliverySource, revalidate_delivery_source_in};
use atomic_core::{renderer_child::CHANNEL_MESSAGE_LIMIT, state::ProjectState};
use atomic_durable::{
    Database, DurableError, DurableRuntime, Durare, DurareContext, Result, WorkflowContext,
    delivery_effect::{self, Admission, DeliveryPlan, DeliverySlot},
    gate::{self, Deployment, GateSpec, OnTimeout, Principal, Tier},
    publication::park_delivery_checkpoint,
    renderer_journal::{FoldPage, Projection, entry_fits_fold},
};
use atomic_graph::{
    renderer_admission::advance_journal_head,
    sqlite::SqliteStore,
    store::{Actor, GraphStore, Lease},
    transactional_claim::validate,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

#[path = "../../../src/delivery_remote.rs"]
#[allow(dead_code)]
mod delivery_remote;
use delivery_remote::DeliveryRemote;

pub(super) const LEASE_TTL: Duration = Duration::from_secs(30);
const APPEND: &str = "renderer-append";
const WAIT: Duration = Duration::from_secs(45);
const SOCKET: &str = "reclaim.sock";

#[derive(Clone, Deserialize)]
struct DeliveryInput {
    plan: DeliveryPlan,
    source: DeliverySource,
    operator: String,
    #[serde(rename = "rendererProposal")]
    renderer_proposal: Value,
}

pub(super) async fn renderer_projection(runtime: &Durare) -> Projection {
    let steps = runtime
        .steps(RUN)
        .await
        .expect("read real renderer checkpoints");
    Projection::from_steps(RUN, &steps, APPEND).expect("project the native renderer journal")
}

pub(super) fn proposal_entry(proposal: &Value, epoch: i64) -> Value {
    let input: std::collections::BTreeMap<String, Value> =
        serde_json::from_value(proposal["input"].clone()).expect("renderer push input object");
    let canonical = serde_json::to_vec(&input).expect("encode the canonical renderer input");
    let input_hash = format!("sha256:{:x}", Sha256::digest(canonical));
    json!({
        "journal": RUN, "epoch": epoch, "seq": 1, "kind": "proposal", "key": proposal["key"],
        "payload": {"tool": proposal["tool"], "inputHash": input_hash, "operationId": RUN},
    })
}

fn append_result(entry: &Value) -> Value {
    assert!(entry_fits_fold(entry, CHANNEL_MESSAGE_LIMIT));
    json!({"entries": [{"entry": entry, "existing": false}]})
}

#[derive(Clone, Copy)]
enum Role {
    Original,
    Replacement,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Replacement => "replacement",
        }
    }

    fn mark(self, root: &Path, phase: &str, value: &Value) {
        let path = root.join(format!("reclaim-{}-{phase}.json", self.name()));
        let temp = path.with_extension("tmp");
        fs::write(
            &temp,
            serde_json::to_vec(value).expect("serialize worker marker"),
        )
        .expect("write worker marker");
        fs::rename(temp, path).expect("publish worker marker");
    }
}

#[derive(Deserialize, Serialize)]
struct Permit {
    mode: String,
    gate: String,
    key: String,
}

#[derive(Deserialize, Serialize)]
struct Inspection {
    key: String,
    receipt: Option<Value>,
}

type Session = BufReader<UnixStream>;

fn failed(message: impl std::fmt::Display) -> DurableError {
    DurableError::Failed(message.to_string())
}

async fn read<T: DeserializeOwned>(session: &mut Session) -> Result<T> {
    let mut message = String::new();
    let bytes = tokio::time::timeout(WAIT, session.read_line(&mut message))
        .await
        .map_err(failed)?
        .map_err(failed)?;
    if bytes == 0 {
        return Err(failed(
            "delivery graph worker closed before writing its message",
        ));
    }
    serde_json::from_str(&message).map_err(failed)
}

async fn write(session: &mut Session, message: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(message).map_err(failed)?;
    bytes.push(b'\n');
    tokio::time::timeout(WAIT, session.get_mut().write_all(&bytes))
        .await
        .map_err(failed)?
        .map_err(failed)
}

pub(super) async fn start_coordinator(root: &Path, id: &str) -> Durare {
    let private = root.join("state/private").join(id);
    let mut runtime = Durare::open(
        &Database::Sqlite(private.join("atomic.db")),
        None,
        LAYOUT_VERSION,
        &format!("project/{id}"),
    )
    .await
    .expect("open the shared approved delivery runtime");
    let listener = Arc::new(UnixListener::bind(root.join(SOCKET)).expect("bind worker socket"));
    runtime.register(
        delivery_effect::WORKFLOW,
        move |ctx: DurareContext, input: DeliveryInput| coordinate(ctx, input, listener.clone()),
    );
    runtime.launch().await.expect("launch delivery coordinator");
    assert_eq!(runtime.recover().await.expect("recover the seeded run"), 1);
    runtime
}

async fn validate_context(ctx: &DurareContext, lease: &Lease) -> Result<()> {
    let lease = lease.clone();
    ctx.control_transaction(move |mut tx| {
        let lease = lease.clone();
        Box::pin(async move { validate(&mut tx, &lease).await })
    })
    .await
}

async fn admit_worker(
    ctx: &DurareContext,
    input: &DeliveryInput,
    listener: &UnixListener,
    role: Role,
) -> Result<(Session, Lease, Permit)> {
    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .map_err(failed)?
        .map_err(failed)?;
    let mut session = BufReader::new(stream);
    let lease: Lease = read(&mut session).await?;
    assert_eq!(lease.item_id, RUN);
    assert_eq!(lease.claimant, role.name());
    validate_context(ctx, &lease).await?;
    if matches!(role, Role::Original) {
        assert_eq!(input.renderer_proposal["epoch"], lease.epoch);
        let entry = proposal_entry(&input.renderer_proposal, lease.epoch);
        let proposal_lease = lease.clone();
        ctx.transaction(APPEND, move |mut tx| {
            let lease = proposal_lease.clone();
            let entry = entry.clone();
            Box::pin(async move {
                advance_journal_head(&mut tx, &lease, RUN, 0, 1).await?;
                Ok(append_result(&entry))
            })
        })
        .await?;
    }
    let admission_lease = lease.clone();
    let source = input.source.clone();
    let admission =
        delivery_effect::admit_checked(ctx, &input.plan, DeliverySlot::Push, move |tx| {
            let lease = admission_lease.clone();
            let source = source.clone();
            Box::pin(async move {
                validate(tx, &lease).await?;
                revalidate_delivery_source_in(tx, &source)
                    .await
                    .map_err(failed)
            })
        })
        .await?;
    let (mode, key) = match (role, admission) {
        (Role::Original, Admission::Dispatch { key }) => ("dispatch", key),
        (Role::Replacement, Admission::Reconcile { key }) => ("reconcile", key),
        (_, admission) => {
            return Err(failed(format!(
                "unexpected native admission: {admission:?}"
            )));
        }
    };
    validate_context(ctx, &lease).await?;
    let permit = Permit {
        mode: mode.into(),
        gate: gate::gate_id(RUN, delivery_effect::GATE_STEP),
        key,
    };
    write(&mut session, &permit).await?;
    Ok((session, lease, permit))
}

async fn coordinate(
    ctx: DurareContext,
    input: DeliveryInput,
    listener: Arc<UnixListener>,
) -> Result<()> {
    assert_eq!(ctx.workflow_id(), RUN);
    assert_eq!(input.operator, OWNER);
    assert_eq!(input.renderer_proposal["journal"], RUN);
    assert_eq!(input.renderer_proposal["tool"]["name"], "git.push");
    assert_eq!(
        renderer_push_request(&input.renderer_proposal),
        input.plan.push
    );
    let source = input.source.clone();
    ctx.transaction("delivery.source", move |mut tx| {
        let source = source.clone();
        Box::pin(async move {
            revalidate_delivery_source_in(&mut tx, &source)
                .await
                .map_err(failed)
        })
    })
    .await?;
    let resolution = gate::gate(
        &ctx,
        delivery_effect::GATE_STEP,
        GateSpec {
            workflow: delivery_effect::WORKFLOW.into(),
            title: delivery_effect::GATE_TITLE.into(),
            show: input.plan.gate_show(),
            evidence: Vec::new(),
            approvers: gate::resolve(
                delivery_effect::GATE_STEP,
                None,
                &Deployment::Local {
                    operator: Principal::local(&input.operator),
                },
            )
            .map_err(failed)?,
            tier: Tier::High,
            timeout: None,
            on_timeout: OnTimeout::Reject,
            question: None,
        },
    )
    .await?;
    assert!(resolution.approved());

    let (original, original_lease, dispatched) =
        admit_worker(&ctx, &input, &listener, Role::Original).await?;
    drop(original);
    let (mut replacement, replacement_lease, reconciled) =
        admit_worker(&ctx, &input, &listener, Role::Replacement).await?;
    assert!(replacement_lease.epoch > original_lease.epoch);
    assert_ne!(replacement_lease.acquisition, original_lease.acquisition);
    assert_eq!(reconciled.key, dispatched.key);
    let inspection: Inspection = read(&mut replacement).await?;
    assert_eq!(inspection.key, reconciled.key);
    assert!(
        inspection.receipt.is_none(),
        "the paused send has no receipt"
    );

    let outcome = json!({
        "journal": RUN, "epoch": replacement_lease.epoch, "seq": 2, "kind": "outcome",
        "key": input.renderer_proposal["key"],
        "payload": {
            "status": "unknown", "outcomeId": reconciled.key,
            "reason": "Effect delivery could not be confirmed",
        },
    });
    park_delivery_checkpoint(&ctx, APPEND, "push", 0, move |tx| {
        let lease = replacement_lease.clone();
        let outcome = outcome.clone();
        Box::pin(async move {
            advance_journal_head(tx, &lease, RUN, 1, 2).await?;
            Ok(append_result(&outcome))
        })
    })
    .await
}

async fn validate_worker(runtime: &Durare, lease: &Lease) -> Result<()> {
    let lease = lease.clone();
    runtime
        .read_transaction(move |mut tx| {
            let lease = lease.clone();
            Box::pin(async move { validate(&mut tx, &lease).await })
        })
        .await
}

#[tokio::test]
#[ignore = "native delivery reclaim subprocess"]
async fn native_delivery_reclaim_worker() {
    let root = PathBuf::from(std::env::var_os("ATOMIC_RECLAIM_ROOT").expect("worker root"));
    let role = match std::env::var("ATOMIC_RECLAIM_ROLE")
        .expect("worker role")
        .as_str()
    {
        "original" => Role::Original,
        "replacement" => Role::Replacement,
        value => panic!("unknown worker role: {value}"),
    };
    let clock = std::env::var("ATOMIC_RECLAIM_CLOCK")
        .expect("worker graph clock")
        .parse::<u64>()
        .expect("Unix seconds");
    let state = ProjectState::resolve(&project(&root)).expect("resolve delivery fixture state");
    let database = state.database();
    let graph = SqliteStore::open(&database, move || UNIX_EPOCH + Duration::from_secs(clock))
        .expect("open graph on the shared delivery database");
    let lease = graph
        .claim(
            Actor::agent(role.name()),
            role.name().into(),
            RUN.into(),
            LEASE_TTL,
        )
        .await
        .expect("claim the delivery graph item")
        .expect("graph item is eligible");
    role.mark(&root, "claimed", &json!({"lease": lease}));

    let runtime = Durare::open(
        &Database::Sqlite(database),
        Some(role.name()),
        LAYOUT_VERSION,
        &format!("project/{}", state.id()),
    )
    .await
    .expect("open worker control transactions");
    let input: DeliveryInput = serde_json::from_value(
        runtime
            .own_run_record(RUN)
            .await
            .expect("read existing approved run")
            .expect("project owns the delivery run")
            .input,
    )
    .expect("decode the frozen delivery input");
    if matches!(role, Role::Replacement) {
        validate_worker(&runtime, &lease)
            .await
            .expect("current fold lease");
        let projection = renderer_projection(&runtime).await;
        let original_epoch = input.renderer_proposal["epoch"]
            .as_i64()
            .expect("original renderer epoch");
        assert!(original_epoch < lease.epoch);
        let proposal = proposal_entry(&input.renderer_proposal, original_epoch);
        assert_eq!(projection.entries(), std::slice::from_ref(&proposal));
        let fold = projection
            .fold(
                lease.epoch,
                None,
                Some(FoldPage::default()),
                CHANNEL_MESSAGE_LIMIT,
            )
            .expect("fold the committed proposal for the replacement");
        role.mark(&root, "folded", &json!({"lease": lease, "fold": fold}));
    }
    let remote = DeliveryRemote::open(&state).expect("open protected counting provider");
    let mut session = BufReader::new(
        UnixStream::connect(root.join(SOCKET))
            .await
            .expect("connect to live delivery coordinator"),
    );
    write(&mut session, &lease)
        .await
        .expect("submit exact graph lease");
    let permit: Permit = read(&mut session).await.expect("receive live admission");
    assert_eq!(permit.gate, gate::gate_id(RUN, delivery_effect::GATE_STEP));
    let mut marker = json!({"lease": lease, "run": RUN, "gate": permit.gate, "key": permit.key});
    match role {
        Role::Original => {
            assert_eq!(permit.mode, "dispatch");
            drop(session);
            role.mark(&root, "intent", &marker);
            // SAFETY: signal only this dedicated test process. The parent waits
            // for the stop before claiming, then resumes or kills and reaps us.
            #[allow(unsafe_code)]
            let stopped = unsafe { libc::raise(libc::SIGSTOP) };
            assert_eq!(stopped, 0, "self SIGSTOP");
            let stale = match validate_worker(&runtime, &lease).await {
                Err(error) => error,
                Ok(()) => {
                    let sent = remote
                        .apply(&input.plan, DeliverySlot::Push, &permit.key, None)
                        .await;
                    panic!("old lease unexpectedly reached provider Apply: {sent:?}");
                }
            };
            assert!(
                matches!(stale, DurableError::Parked { scope: Some(scope), .. } if scope == RUN)
            );
            let stale = runtime
                .control_transaction(move |mut tx| {
                    let lease = lease.clone();
                    Box::pin(async move { advance_journal_head(&mut tx, &lease, RUN, 1, 2).await })
                })
                .await
                .expect_err("old lease cannot advance the journal");
            assert!(
                matches!(stale, DurableError::Parked { scope: Some(scope), .. } if scope == RUN)
            );
            marker["code"] = json!("stale-epoch");
            role.mark(&root, "denied", &marker);
        }
        Role::Replacement => {
            assert_eq!(permit.mode, "reconcile");
            validate_worker(&runtime, &lease)
                .await
                .expect("current reconciliation lease");
            let receipt = remote
                .inspect(&input.plan, DeliverySlot::Push, &permit.key, None)
                .await
                .expect("the counting provider responded to Inspect");
            assert!(receipt.is_none());
            write(
                &mut session,
                &Inspection {
                    key: permit.key,
                    receipt,
                },
            )
            .await
            .expect("report exact Inspect miss to the parked workflow");
            marker["receipt"] = Value::Null;
            role.mark(&root, "inspection", &marker);
        }
    }
}
