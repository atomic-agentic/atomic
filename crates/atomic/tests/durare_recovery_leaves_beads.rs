// SPDX-License-Identifier: Apache-2.0
//! Recover a host workflow while a claim in the same database stays live.

use atomic_durable::{DurableRuntime, Durare, DurareContext, Param, RunStatus, WorkflowContext};
use atomic_graph::{
    sqlite::SqliteStore,
    store::{Actor, Draft, GraphStore, Status},
};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

const BEAD: &str = "at-recovery";
const CLAIMANT: &str = "bead-worker";
const WORKFLOW: &str = "host-recovery-fixture";
const WAIT: Duration = Duration::from_secs(10);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ClaimSnapshot {
    status: String,
    item_epoch: i64,
    claimant: String,
    lease_epoch: i64,
    session: i64,
    acquisition: String,
    expires_at: i64,
}

type GraphDump = Vec<(String, Vec<String>)>;

fn identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

async fn snapshot(rt: &Durare) -> (ClaimSnapshot, GraphDump) {
    rt.read_transaction(|mut tx| {
        Box::pin(async move {
            let row = tx
                .query_one(
                    "SELECT i.status, i.claim_epoch, l.claimant, l.epoch, l.session, \
                            l.acquisition, l.expires_at \
                     FROM atomic_graph_items i JOIN atomic_graph_leases l ON l.item_id=i.id \
                     WHERE i.id=?",
                    &[Param::Text(BEAD.into())],
                )
                .await?;
            let claim = ClaimSnapshot {
                status: row.text("status")?,
                item_epoch: row.int("claim_epoch")?,
                claimant: row.text("claimant")?,
                lease_epoch: row.int("epoch")?,
                session: row.int("session")?,
                acquisition: row.text("acquisition")?,
                expires_at: row.int("expires_at")?,
            };

            // Enumerate the graph's tables, including empty tables and FTS shadow
            // tables. Encode type and content so NULL, empty data and embedded NUL
            // bytes stay distinct. Sorting keeps duplicate rows and ignores row order.
            let tables = tx
                .query_all(
                    "SELECT name FROM sqlite_schema \
                     WHERE type='table' AND name GLOB 'atomic_graph_*' ORDER BY name",
                    &[],
                )
                .await?;
            let mut dump = Vec::new();
            for table in tables {
                let name = table.text("name")?;
                let columns = tx
                    .query_all(
                        "SELECT name FROM pragma_table_info(?) ORDER BY cid",
                        &[Param::Text(name.clone())],
                    )
                    .await?;
                let mut fields = Vec::new();
                for column in columns {
                    let col = identifier(&column.text("name")?);
                    fields.push(format!(
                        "typeof({col}) || ':' || CASE typeof({col}) \
                         WHEN 'real' THEN printf('%!.26g', {col}) \
                         ELSE hex(CAST({col} AS BLOB)) END"
                    ));
                }
                let fields = fields.join(" || '|' || ");
                let table = identifier(&name);
                let rows = tx
                    .query_all(
                        &format!("SELECT {fields} AS contents FROM {table} ORDER BY contents"),
                        &[],
                    )
                    .await?;
                let contents = rows
                    .into_iter()
                    .map(|row| row.text("contents"))
                    .collect::<atomic_durable::Result<Vec<_>>>()?;
                dump.push((name, contents));
            }
            Ok((claim, dump))
        })
    })
    .await
    .expect("snapshot the live claim and graph tables")
}

fn register(rt: &mut Durare, calls: Arc<AtomicUsize>, park: Option<Arc<Notify>>) {
    rt.register(WORKFLOW, move |ctx: DurareContext, (): ()| {
        let calls = Arc::clone(&calls);
        let park = park.clone();
        async move {
            let saved = ctx
                .step("checkpoint", move |_| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(41_i64)
                })
                .await?;
            if let Some(park) = park {
                park.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(saved + 1)
        }
    });
}

#[tokio::test]
async fn durare_recovery_leaves_a_live_bead_claim_alone() {
    let nonce = getrandom::u64().expect("random scratch directory suffix");
    let root = std::env::temp_dir().join(format!("atomic-durare-recovery-{nonce:016x}"));
    std::fs::create_dir(&root).expect("create scratch directory");
    let root = Scratch(root);
    let database = root.0.join("atomic.db");

    let now = SystemTime::now();
    let lease_for = Duration::from_secs(3600);
    let graph = SqliteStore::open(&database, move || now).expect("open graph store");
    graph
        .create_item(
            Actor::agent(CLAIMANT),
            "create-recovery-bead".into(),
            Draft::new(BEAD, "Keep the live claim"),
        )
        .await
        .expect("create bead");
    let lease = graph
        .claim(
            Actor::agent(CLAIMANT),
            CLAIMANT.into(),
            BEAD.into(),
            lease_for,
        )
        .await
        .expect("claim bead")
        .expect("bead was ready");
    assert_eq!(lease.epoch, 1, "the first claim advanced the epoch");

    // Use the bead's identifier as the workflow ID to exercise the same key in
    // both stores. Stop the first executor after its checkpoint with the run
    // still pending, then reopen under the same executor identity.
    let calls = Arc::new(AtomicUsize::new(0));
    let parked = Arc::new(Notify::new());
    let mut first = Durare::sqlite(&database).await.expect("open first engine");
    register(&mut first, Arc::clone(&calls), Some(Arc::clone(&parked)));
    first.launch().await.expect("launch first engine");
    first
        .start(WORKFLOW, BEAD, ())
        .await
        .expect("start host workflow");
    tokio::time::timeout(WAIT, parked.notified())
        .await
        .expect("first execution reached its checkpoint");
    first
        .shutdown(Duration::ZERO)
        .await
        .expect("fence first engine");
    drop(first);

    let mut reopened = Durare::sqlite(&database).await.expect("reopen engine");
    register(&mut reopened, Arc::clone(&calls), None);
    reopened.launch().await.expect("launch recovering engine");
    assert_eq!(
        reopened.status(BEAD).await.expect("read interrupted run"),
        Some(RunStatus::Pending)
    );

    let (claim_before, graph_before) = snapshot(&reopened).await;
    for table in ["atomic_graph_items", "atomic_graph_leases"] {
        assert!(
            graph_before
                .iter()
                .any(|(name, rows)| name == table && !rows.is_empty()),
            "{table} is missing from the graph dump or has no rows"
        );
    }
    let expiry = (now + lease_for)
        .duration_since(UNIX_EPOCH)
        .expect("lease expires after the Unix epoch");
    assert_eq!(
        claim_before,
        ClaimSnapshot {
            status: Status::InProgress.as_str().into(),
            item_epoch: lease.epoch,
            claimant: CLAIMANT.into(),
            lease_epoch: lease.epoch,
            session: i64::try_from(lease.session).expect("lease session fits SQLite integer"),
            acquisition: lease.acquisition,
            expires_at: i64::try_from(expiry.as_millis()).expect("expiry fits SQLite integer"),
        }
    );

    assert_eq!(reopened.recover().await.expect("recover pending runs"), 1);
    let output: i64 = tokio::time::timeout(WAIT, reopened.result(BEAD))
        .await
        .expect("recovered run finished")
        .expect("recovered run succeeded");
    assert_eq!(output, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "checkpoint was replayed");

    let (claim_after, graph_after) = snapshot(&reopened).await;
    assert_eq!(claim_after, claim_before, "the live claim changed");
    assert_eq!(graph_after, graph_before, "graph table rows changed");
    reopened
        .shutdown(WAIT)
        .await
        .expect("shut down recovering engine");
}
