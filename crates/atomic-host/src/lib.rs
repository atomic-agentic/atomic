// SPDX-License-Identifier: Apache-2.0
//! Canonical Atomic 0.4 Host service backed by `atomic-durable::Durare`
//! and `atomic-durable::renderer_journal::Projection`.
//!
//! Every journal append (reads, turns, tool results, state, settlements) is committed as a
//! durable `Durare` `renderer-append` transaction step in SQLite alongside an epoch fence,
//! so crashing or killing the host mid-run recovers cleanly on restart without re-executing
//! committed turns or tool calls.

pub mod ipc;
pub mod lite_tools;
pub mod protocol;

use crate::lite_tools::{LiteEndpoint, execute_lite_turn};
use crate::protocol::{AgentSpec, AppendEntry, HostErrorWire, HostEvent, Segment, TurnRequest};
use anyhow::{Context, Result};
use atomic_durable::{
    DEFAULT_VERSION, Database, DurableError, DurableRuntime, Durare, Param, RunStatus, StepRecord,
    WorkflowContext,
    renderer_journal::{APPEND_OPERATION, FoldPage, Projection, entry_fits_fold},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

const WORKFLOW_NAME: &str = "atomic.renderer.journal";
const APPEND_TOPIC: &str = "renderer-append-input";
const RECV_WAIT: Duration = Duration::from_secs(3600);
const REPLY_WAIT: Duration = Duration::from_secs(30);
/// Maximum framed reply size (8 MiB, matching `atomal/src/channel/wire.ts`).
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Configuration for opening an [`AtomicHost`] backed by SQLite `Durare`.
#[derive(Clone, Debug)]
pub struct HostConfig {
    /// Path to the durable SQLite database file backing `Durare`.
    pub db_path: PathBuf,
    /// Project key stored with Durare runs (default: `"atomic-tsx/local"`).
    pub project: Option<String>,
    /// Override model base URL (otherwise read from `ATOMIC_MODEL_BASE_URL`).
    pub base_url: Option<String>,
    /// Override model name (otherwise read from `ATOMIC_MODEL`).
    pub model: Option<String>,
    /// Per-turn HTTP timeout (default: 120s).
    pub turn_timeout: Option<Duration>,
    /// Whether to recover pending journal workflows on startup (default: `true`).
    pub recover_pending: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            db_path: PathBuf::new(),
            project: None,
            base_url: None,
            model: None,
            turn_timeout: None,
            recover_pending: true,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct DurableAppendRequest {
    receipt: String,
    epoch: i64,
    entries: Vec<Value>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RecordedEntry {
    entry: Value,
    existing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct DurableAdmission {
    receipt: String,
    entries: Option<Vec<RecordedEntry>>,
}

fn random_receipt() -> std::result::Result<String, HostErrorWire> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| unavailable(format!("generate receipt: {e}")))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

const RENDERER_OWNED_KINDS: &[&str] = &["read", "state", "settle", "delivery"];

fn validate_renderer_append(
    journal: &str,
    entries: &[AppendEntry],
) -> std::result::Result<(), HostErrorWire> {
    let root = Segment {
        name: journal.to_owned(),
        id: None,
        attempt: None,
    };
    for entry in entries {
        if !RENDERER_OWNED_KINDS.contains(&entry.kind.as_str()) {
            return Err(HostErrorWire {
                code: "invalid",
                message: format!("renderer cannot append a host-owned entry ({})", entry.kind),
            });
        }
        if entry.key.first() != Some(&root) {
            return Err(HostErrorWire {
                code: "invalid",
                message: "entry is outside the renderer scope".into(),
            });
        }
        if entry.kind == "delivery" && entry.answers.is_none() {
            return Err(HostErrorWire {
                code: "invalid",
                message: "delivery entry requires an answers sequence".into(),
            });
        }
        let mut wire = json!({
            "journal": journal,
            "seq": 1_u64,
            "epoch": 1_i64,
            "key": &entry.key,
            "kind": &entry.kind,
            "payload": &entry.payload,
        });
        if let Some(answers) = entry.answers {
            wire["answers"] = json!(answers);
        }
        if !entry_fits_fold(&wire, MAX_FRAME_BYTES) {
            return Err(HostErrorWire {
                code: "invalid",
                message: "journal entry exceeds the channel limit".into(),
            });
        }
    }
    Ok(())
}

/// Durable `Durare` workflow owning one Atomic TSX journal.
async fn journal_workflow(ctx: impl WorkflowContext, (): ()) -> atomic_durable::Result<Vec<Value>> {
    let run = ctx.workflow_id().to_owned();
    let done_key = json!([{ "name": run }, { "name": "$settle" }]);
    let mut history: Vec<Value> = Vec::new();

    loop {
        let Some(request) = ctx
            .recv::<DurableAppendRequest>(APPEND_TOPIC, RECV_WAIT)
            .await?
        else {
            continue;
        };
        let prior = history.clone();
        let run_id = run.clone();
        let admission = ctx
            .transaction(APPEND_OPERATION, move |mut tx| {
                let req = request.clone();
                let prior = prior.clone();
                let run_id = run_id.clone();
                Box::pin(async move {
                    let claim = tx
                        .query_opt(
                            "SELECT epoch, status FROM atomic_host_claims WHERE journal = ?",
                            &[Param::Text(run_id.clone())],
                        )
                        .await?
                        .map(|row| Ok::<_, DurableError>((row.int("epoch")?, row.text("status")?)))
                        .transpose()?;

                    let Some((current_epoch, status)) = claim else {
                        return Ok(DurableAdmission {
                            receipt: req.receipt,
                            entries: None,
                        });
                    };

                    if current_epoch != req.epoch || status != "open" {
                        return Ok(DurableAdmission {
                            receipt: req.receipt,
                            entries: None,
                        });
                    }

                    let mut recorded = Vec::with_capacity(req.entries.len());
                    let mut head = prior
                        .last()
                        .and_then(|e| e["seq"].as_u64())
                        .unwrap_or(0);

                    for mut entry in req.entries {
                        let kind = entry["kind"].as_str().unwrap_or_default().to_owned();
                        let deduped = matches!(
                            kind.as_str(),
                            "read" | "settle" | "turn" | "admission" | "delivery"
                        );
                        let existing = if deduped {
                            prior
                                .iter()
                                .chain(recorded.iter().map(|r: &RecordedEntry| &r.entry))
                                .find(|p| {
                                    p["kind"] == entry["kind"]
                                        && if kind == "delivery" {
                                            entry.get("answers").is_some_and(|a| {
                                                !a.is_null() && p.get("answers") == Some(a)
                                            })
                                        } else {
                                            p["key"] == entry["key"]
                                        }
                                })
                                .cloned()
                        } else {
                            None
                        };

                        if let Some(prev) = existing {
                            recorded.push(RecordedEntry {
                                entry: prev,
                                existing: true,
                            });
                        } else {
                            head += 1;
                            entry["seq"] = json!(head);
                            entry["journal"] = json!(run_id);
                            entry["epoch"] = json!(req.epoch);
                            recorded.push(RecordedEntry {
                                entry,
                                existing: false,
                            });
                        }
                    }

                    if let Some(last) = recorded.iter().rfind(|r| !r.existing) {
                        let new_head = last.entry["seq"].as_u64().unwrap_or(0) as i64;
                        tx.execute(
                            "INSERT INTO atomic_renderer_journal_heads (run_id, item_id, head) VALUES (?, ?, ?) \
                             ON CONFLICT(run_id) DO UPDATE SET head = excluded.head",
                            &[
                                Param::Text(run_id.clone()),
                                Param::Text(run_id.clone()),
                                Param::Int(new_head),
                            ],
                        )
                        .await?;
                    }

                    Ok(DurableAdmission {
                        receipt: req.receipt,
                        entries: Some(recorded),
                    })
                })
            })
            .await?;

        if let Some(items) = admission.entries {
            for item in items {
                if !item.existing {
                    history.push(item.entry);
                }
            }
        }

        if history
            .iter()
            .any(|e| e["kind"] == "settle" && e["key"] == done_key)
        {
            return Ok(history);
        }
    }
}

fn find_admission(steps: &[StepRecord], receipt: &str) -> Option<DurableAdmission> {
    steps.iter().rev().find_map(|step| {
        if step.name != APPEND_OPERATION {
            return None;
        }
        let out = step.output.as_ref()?;
        let parsed: DurableAdmission = serde_json::from_value(out.clone()).ok()?;
        (parsed.receipt == receipt).then_some(parsed)
    })
}

struct ActiveCall {
    token: CancellationToken,
    nonce: u64,
}

struct CallGuard<'a> {
    map: &'a Mutex<HashMap<String, ActiveCall>>,
    call_id: String,
    nonce: u64,
}

impl Drop for CallGuard<'_> {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&self.call_id)
            .is_some_and(|existing| existing.nonce == self.nonce)
        {
            guard.remove(&self.call_id);
        }
    }
}

enum ClaimOutcome {
    NotFound,
    Closed,
    Held(i64),
}

enum CloseOutcome {
    NotFound,
    StaleEpoch(i64),
    Closed,
}

type TurnLockKey = (String, Vec<Segment>);
type ActiveTurnLocks = tokio::sync::Mutex<HashMap<TurnLockKey, Arc<tokio::sync::Mutex<()>>>>;

/// Process-wide Atomic Host backed by `atomic-durable::Durare` on SQLite.
pub struct AtomicHost {
    config: HostConfig,
    durare: Arc<Durare>,
    http: reqwest::Client,
    in_flight: Mutex<HashMap<String, ActiveCall>>,
    next_call_nonce: std::sync::atomic::AtomicU64,
    active_turns: ActiveTurnLocks,
    events: broadcast::Sender<HostEvent>,
}

impl AtomicHost {
    /// Opens the SQLite `Durare` store, registers the durable journal workflow, launches
    /// `Durare`, and optionally recovers any pending journals left by a prior crash.
    pub async fn open(config: HostConfig) -> Result<Arc<Self>> {
        if let Some(parent) = config.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }

        let project = config
            .project
            .clone()
            .unwrap_or_else(|| "atomic-tsx/local".into());

        let mut durare = Durare::open(
            &Database::Sqlite(config.db_path.clone()),
            None,
            DEFAULT_VERSION,
            &project,
        )
        .await
        .map_err(|e| anyhow::anyhow!("open Durare SQLite store: {e}"))?;

        durare
            .control_transaction(|mut tx| {
                Box::pin(async move {
                    tx.execute(
                        "CREATE TABLE IF NOT EXISTS atomic_host_claims (
                            journal TEXT PRIMARY KEY,
                            epoch INTEGER NOT NULL DEFAULT 0,
                            status TEXT NOT NULL DEFAULT 'open',
                            result TEXT
                        )",
                        &[],
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("init atomic_host_claims table: {e}"))?;

        durare.register(WORKFLOW_NAME, journal_workflow);
        durare
            .launch()
            .await
            .map_err(|e| anyhow::anyhow!("launch Durare engine: {e}"))?;

        if config.recover_pending {
            let recovered = durare
                .recover()
                .await
                .map_err(|e| anyhow::anyhow!("recover pending Durare workflows: {e}"))?;
            if recovered > 0 {
                eprintln!("atomic-host: Durare recovered {recovered} pending journal workflow(s)");
            }
        }

        let timeout = config.turn_timeout.unwrap_or(Duration::from_secs(120));
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .context("build pooled HTTP client")?;

        let (events, _) = broadcast::channel(512);
        Ok(Arc::new(Self {
            config,
            durare: Arc::new(durare),
            http,
            in_flight: Mutex::new(HashMap::new()),
            next_call_nonce: std::sync::atomic::AtomicU64::new(1),
            active_turns: tokio::sync::Mutex::new(HashMap::new()),
            events,
        }))
    }

    /// Subscribes to asynchronous [`HostEvent`] notifications emitted by this host.
    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.events.subscribe()
    }

    /// Immediately cancels an in-flight turn identified by `call_id`.
    pub fn cancel(&self, call_id: &str) -> bool {
        if let Some(active) = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id)
        {
            active.token.cancel();
            true
        } else {
            false
        }
    }

    /// Cancels all in-flight turns and shuts down the underlying `Durare` engine cleanly.
    pub async fn shutdown(&self) {
        let tokens: Vec<CancellationToken> = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, active)| active.token)
            .collect();
        for t in tokens {
            t.cancel();
        }
        let _ = self.durare.shutdown(Duration::from_secs(5)).await;
    }

    fn emit(&self, event: HostEvent) {
        let _ = self.events.send(event);
    }

    fn resolve_endpoint(&self) -> Result<LiteEndpoint> {
        let base_url = self
            .config
            .base_url
            .clone()
            .or_else(|| env::var("ATOMIC_MODEL_BASE_URL").ok())
            .context("set ATOMIC_MODEL_BASE_URL or configure model endpoint")?;
        let model = self
            .config
            .model
            .clone()
            .or_else(|| env::var("ATOMIC_MODEL").ok())
            .context("set ATOMIC_MODEL or configure model name")?;
        Ok(LiteEndpoint {
            base_url,
            model,
            api_key: env::var("ATOMIC_MODEL_API_KEY").ok(),
        })
    }

    async fn check_epoch(
        &self,
        journal: &str,
        epoch: i64,
    ) -> std::result::Result<(), HostErrorWire> {
        let j = journal.to_owned();
        let current = self
            .durare
            .read_transaction(move |mut tx| {
                let j = j.clone();
                Box::pin(async move {
                    tx.query_opt(
                        "SELECT epoch, status FROM atomic_host_claims WHERE journal = ?",
                        &[Param::Text(j)],
                    )
                    .await?
                    .map(|row| Ok::<_, DurableError>((row.int("epoch")?, row.text("status")?)))
                    .transpose()
                })
            })
            .await
            .map_err(unavailable)?;

        match current {
            None => Err(HostErrorWire {
                code: "not-found",
                message: format!("Journal {journal} does not exist"),
            }),
            Some((cur, status)) if cur != epoch || status != "open" => Err(HostErrorWire {
                code: "stale-epoch",
                message: format!(
                    "Stale epoch {epoch} for journal {journal} (current: {cur}, status: {status})"
                ),
            }),
            Some(_) => Ok(()),
        }
    }

    async fn project(&self, journal: &str) -> std::result::Result<Projection, HostErrorWire> {
        let steps = self.durare.steps(journal).await.map_err(unavailable)?;
        Projection::from_steps(journal, &steps, APPEND_OPERATION).map_err(unavailable)
    }

    /// Dispatches one canonical `Host` RPC method backed by `Durare`.
    pub async fn dispatch(
        &self,
        method: &str,
        params: Value,
        call_id: Option<String>,
    ) -> std::result::Result<Value, HostErrorWire> {
        match method {
            "hello" => Ok(json!({
                "protocol": params.get("protocol").and_then(Value::as_u64).unwrap_or(1),
                "host": "atomic-host-durare"
            })),
            "createJournal" => {
                let journal = require_str(&params, "journal")?.to_owned();
                let j_row = journal.clone();
                self.durare
                    .control_transaction(move |mut tx| {
                        let j_row = j_row.clone();
                        Box::pin(async move {
                            tx.execute(
                                "INSERT OR IGNORE INTO atomic_host_claims (journal, epoch, status) VALUES (?, 0, 'open')",
                                &[Param::Text(j_row)],
                            )
                            .await?;
                            Ok(())
                        })
                    })
                    .await
                    .map_err(unavailable)?;

                self.durare
                    .start(WORKFLOW_NAME, &journal, ())
                    .await
                    .map_err(unavailable)?;
                Ok(Value::Null)
            }
            "claim" => {
                let journal = require_str(&params, "journal")?.to_owned();
                let j_row = journal.clone();
                let outcome = self
                    .durare
                    .control_transaction(move |mut tx| {
                        let j_row = j_row.clone();
                        Box::pin(async move {
                            let existing = tx
                                .query_opt(
                                    "SELECT epoch, status FROM atomic_host_claims WHERE journal = ?",
                                    &[Param::Text(j_row.clone())],
                                )
                                .await?
                                .map(|row| {
                                    Ok::<_, DurableError>((row.int("epoch")?, row.text("status")?))
                                })
                                .transpose()?;
                            let Some((cur, status)) = existing else {
                                return Ok(ClaimOutcome::NotFound);
                            };
                            if status == "done" {
                                return Ok(ClaimOutcome::Closed);
                            }
                            let next = cur + 1;
                            tx.execute(
                                "UPDATE atomic_host_claims SET epoch = ?, status = 'open' WHERE journal = ? AND epoch = ? AND status != 'done'",
                                &[Param::Int(next), Param::Text(j_row), Param::Int(cur)],
                            )
                            .await?;
                            Ok(ClaimOutcome::Held(next))
                        })
                    })
                    .await
                    .map_err(unavailable)?;

                match outcome {
                    ClaimOutcome::NotFound => Err(HostErrorWire {
                        code: "not-found",
                        message: format!("Journal {journal} does not exist"),
                    }),
                    ClaimOutcome::Closed => Err(HostErrorWire {
                        code: "stale-epoch",
                        message: format!("Journal {journal} is already closed"),
                    }),
                    ClaimOutcome::Held(epoch) => Ok(json!({ "status": "held", "epoch": epoch })),
                }
            }
            "append" => {
                let journal = require_str(&params, "journal")?;
                let epoch = require_i64(&params, "epoch")?;
                let entries: Vec<AppendEntry> =
                    serde_json::from_value(params["entries"].clone()).map_err(invalid)?;
                validate_renderer_append(journal, &entries)?;
                let recorded = self
                    .append_entries_internal(journal, epoch, entries)
                    .await?;
                Ok(json!({ "entries": recorded }))
            }
            "fold" => {
                let journal = require_str(&params, "journal")?;
                let epoch = require_i64(&params, "epoch")?;
                self.check_epoch(journal, epoch).await?;
                let after = params.get("after").and_then(Value::as_u64);
                let page = params
                    .get("page")
                    .filter(|v| !v.is_null())
                    .map(|v| serde_json::from_value::<FoldPage>(v.clone()))
                    .transpose()
                    .map_err(invalid)?;
                let projection = self.project(journal).await?;
                projection
                    .fold(epoch, after, page, MAX_FRAME_BYTES)
                    .map_err(|(code, msg)| HostErrorWire {
                        code,
                        message: msg.to_owned(),
                    })
            }
            "turn" => {
                let req: TurnRequest = serde_json::from_value(params).map_err(invalid)?;
                let token = CancellationToken::new();
                let cid = match call_id.or_else(|| req.call_id.clone()) {
                    Some(existing) => existing,
                    None => random_receipt()?,
                };
                let nonce = self
                    .next_call_nonce
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                {
                    let mut guard = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.contains_key(&cid) {
                        return Err(HostErrorWire {
                            code: "invalid",
                            message: format!("duplicate in-flight turn callId {cid}"),
                        });
                    }
                    guard.insert(
                        cid.clone(),
                        ActiveCall {
                            token: token.clone(),
                            nonce,
                        },
                    );
                }
                let _call_guard = CallGuard {
                    map: &self.in_flight,
                    call_id: cid,
                    nonce,
                };
                self.run_turn(req, token).await
            }
            "cancel" => {
                if let Some(cid) = params.get("callId").and_then(Value::as_str) {
                    self.cancel(cid);
                }
                Ok(Value::Null)
            }
            "close" => {
                let journal = require_str(&params, "journal")?.to_owned();
                let epoch = require_i64(&params, "epoch")?;
                let status = params
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done")
                    .to_owned();
                let result_json = params
                    .get("result")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "null".into());
                let j_row = journal.clone();
                let outcome = self
                    .durare
                    .control_transaction(move |mut tx| {
                        let journal = j_row.clone();
                        let status = status.clone();
                        let result_json = result_json.clone();
                        Box::pin(async move {
                            let existing = tx
                                .query_opt(
                                    "SELECT epoch, status FROM atomic_host_claims WHERE journal = ?",
                                    &[Param::Text(journal.clone())],
                                )
                                .await?
                                .map(|row| {
                                    Ok::<_, DurableError>((row.int("epoch")?, row.text("status")?))
                                })
                                .transpose()?;
                            let Some((cur, cur_status)) = existing else {
                                return Ok(CloseOutcome::NotFound);
                            };
                            if cur != epoch || cur_status != "open" {
                                return Ok(CloseOutcome::StaleEpoch(cur));
                            }
                            tx.execute(
                                "UPDATE atomic_host_claims SET status = ?, result = ? WHERE journal = ? AND epoch = ? AND status = 'open'",
                                &[
                                    Param::Text(status),
                                    Param::Text(result_json),
                                    Param::Text(journal),
                                    Param::Int(epoch),
                                ],
                            )
                            .await?;
                            Ok(CloseOutcome::Closed)
                        })
                    })
                    .await
                    .map_err(unavailable)?;
                match outcome {
                    CloseOutcome::NotFound => Err(HostErrorWire {
                        code: "not-found",
                        message: format!("Journal {journal} does not exist"),
                    }),
                    CloseOutcome::StaleEpoch(cur) => Err(HostErrorWire {
                        code: "stale-epoch",
                        message: format!(
                            "Stale epoch {epoch} for journal {journal} (current: {cur})"
                        ),
                    }),
                    CloseOutcome::Closed => Ok(Value::Null),
                }
            }
            "status" => {
                let journal = require_str(&params, "journal")?;
                let status = self.durare.status(journal).await.map_err(unavailable)?;
                let steps = self.durare.steps(journal).await.map_err(unavailable)?;
                let append_steps = steps.iter().filter(|s| s.name == APPEND_OPERATION).count();
                Ok(json!({
                    "journal": journal,
                    "durareStatus": format!("{status:?}"),
                    "appendSteps": append_steps,
                    "totalSteps": steps.len(),
                }))
            }
            other => Err(HostErrorWire {
                code: "invalid",
                message: format!("Unknown Host RPC method: {other}"),
            }),
        }
    }

    async fn append_entries_internal(
        &self,
        journal: &str,
        epoch: i64,
        entries: Vec<AppendEntry>,
    ) -> std::result::Result<Vec<Value>, HostErrorWire> {
        self.check_epoch(journal, epoch).await?;
        let wf_status = self.durare.status(journal).await.map_err(unavailable)?;
        if wf_status != Some(RunStatus::Pending) {
            return Err(HostErrorWire {
                code: "stale-epoch",
                message: format!("Journal {journal} workflow is already settled ({wf_status:?})"),
            });
        }
        let receipt = random_receipt()?;
        let wire_entries: Vec<Value> = entries
            .into_iter()
            .map(|item| {
                let mut obj = json!({
                    "key": item.key,
                    "kind": item.kind,
                    "payload": item.payload,
                });
                if let Some(answers) = item.answers {
                    obj["answers"] = json!(answers);
                }
                obj
            })
            .collect();

        let request = DurableAppendRequest {
            receipt: receipt.clone(),
            epoch,
            entries: wire_entries,
        };

        self.durare
            .send(journal, APPEND_TOPIC, request, &receipt)
            .await
            .map_err(unavailable)?;

        let admission = tokio::time::timeout(REPLY_WAIT, async {
            loop {
                let steps = self.durare.steps(journal).await.map_err(unavailable)?;
                if let Some(found) = find_admission(&steps, &receipt) {
                    return Ok::<_, HostErrorWire>(found);
                }
                let current_status = self.durare.status(journal).await.map_err(unavailable)?;
                if current_status != Some(RunStatus::Pending) {
                    let steps = self.durare.steps(journal).await.map_err(unavailable)?;
                    if let Some(found) = find_admission(&steps, &receipt) {
                        return Ok(found);
                    }
                    return Err(HostErrorWire {
                        code: "stale-epoch",
                        message: format!(
                            "Journal {journal} workflow ended before admitting append ({current_status:?})"
                        ),
                    });
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .map_err(|_| HostErrorWire {
            code: "unavailable",
            message: format!("timed out waiting for Durare append on journal {journal}"),
        })??;

        let Some(recorded) = admission.entries else {
            return Err(HostErrorWire {
                code: "stale-epoch",
                message: format!("Durare rejected stale epoch {epoch} for journal {journal}"),
            });
        };

        let mut out = Vec::with_capacity(recorded.len());
        for item in recorded {
            if !item.existing
                && let Some(seq) = item.entry["seq"].as_u64()
            {
                self.emit(HostEvent {
                    kind: "journal:append".into(),
                    journal: journal.to_owned(),
                    seq: Some(seq),
                    turn: None,
                    engine: None,
                    usage: None,
                    pid: Some(std::process::id()),
                });
            }
            out.push(json!({ "entry": item.entry, "existing": item.existing }));
        }
        Ok(out)
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, HostErrorWire> {
        let root = Segment {
            name: req.journal.clone(),
            id: None,
            attempt: None,
        };
        if req.key.first() != Some(&root) {
            return Err(HostErrorWire {
                code: "invalid",
                message: "turn key is outside the journal scope".into(),
            });
        }
        self.check_epoch(&req.journal, req.epoch).await?;

        // Serialize concurrent turn requests targeting the exact same (journal, key)
        // so only one model turn executes if two RPCs race.
        let turn_lock_key = (req.journal.clone(), req.key.clone());
        let turn_mutex = {
            let mut active = self.active_turns.lock().await;
            Arc::clone(
                active
                    .entry(turn_lock_key.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        let _turn_permit = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(HostErrorWire {
                    code: "cancelled",
                    message: "turn cancelled while waiting for in-flight turn lock".into(),
                });
            }
            guard = turn_mutex.lock() => guard,
        };

        let result = self.run_turn_locked(req, cancel).await;

        drop(_turn_permit);
        {
            let mut active = self.active_turns.lock().await;
            if active
                .get(&turn_lock_key)
                .is_some_and(|m| Arc::strong_count(m) == 2)
            {
                active.remove(&turn_lock_key);
            }
        }

        result
    }

    async fn run_turn_locked(
        &self,
        req: TurnRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, HostErrorWire> {
        self.check_epoch(&req.journal, req.epoch).await?;

        let projection = self.project(&req.journal).await?;
        let already_recorded = projection.entries().iter().any(|e| {
            e["kind"] == "turn"
                && serde_json::from_value::<Vec<Segment>>(e["key"].clone())
                    .map(|k| k == req.key)
                    .unwrap_or(false)
        });
        if already_recorded {
            return Ok(json!({ "status": "existing" }));
        }

        let turn_num = req
            .key
            .last()
            .and_then(|s| s.id.as_deref())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);

        let endpoint = self.resolve_endpoint().map_err(unavailable)?;

        match req.agent {
            AgentSpec::Lite {
                model,
                instructions,
                tools,
                output_schema,
            } => {
                self.emit(HostEvent {
                    kind: "turn:start".into(),
                    journal: req.journal.clone(),
                    seq: None,
                    turn: Some(turn_num),
                    engine: Some("lite".into()),
                    usage: None,
                    pid: Some(std::process::id()),
                });

                let reply = execute_lite_turn(
                    &self.http,
                    &endpoint,
                    model.as_deref(),
                    &instructions,
                    &req.messages,
                    &tools,
                    output_schema.as_ref(),
                    req.reserve_tokens,
                    cancel.clone(),
                )
                .await
                .map_err(|err| {
                    if cancel.is_cancelled() {
                        HostErrorWire {
                            code: "cancelled",
                            message: err.to_string(),
                        }
                    } else {
                        unavailable(err)
                    }
                })?;

                let payload = json!({
                    "status": "completed",
                    "output": reply.output,
                    "toolCalls": reply.tool_calls,
                    "usage": reply.usage,
                    "threadId": reply.thread_id,
                    "turnId": reply.turn_id,
                    "engine": "lite",
                    "pid": std::process::id(),
                });

                self.append_entries_internal(
                    &req.journal,
                    req.epoch,
                    vec![AppendEntry {
                        key: req.key,
                        kind: "turn".into(),
                        payload,
                        answers: None,
                    }],
                )
                .await?;

                self.emit(HostEvent {
                    kind: "turn:done".into(),
                    journal: req.journal,
                    seq: None,
                    turn: Some(turn_num),
                    engine: Some("lite".into()),
                    usage: Some(reply.usage),
                    pid: Some(std::process::id()),
                });

                Ok(json!({ "status": "started" }))
            }
            AgentSpec::Codex { .. } => Err(HostErrorWire {
                code: "unavailable",
                message: "Codex turns are served through the Codex runtime host path".into(),
            }),
        }
    }
}

fn require_str<'a>(params: &'a Value, field: &str) -> std::result::Result<&'a str, HostErrorWire> {
    params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| HostErrorWire {
            code: "invalid",
            message: format!("missing string field `{field}`"),
        })
}

fn require_i64(params: &Value, field: &str) -> std::result::Result<i64, HostErrorWire> {
    params
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| HostErrorWire {
            code: "invalid",
            message: format!("missing integer field `{field}`"),
        })
}

fn invalid(err: impl std::fmt::Display) -> HostErrorWire {
    HostErrorWire {
        code: "invalid",
        message: err.to_string(),
    }
}

fn unavailable(err: impl std::fmt::Display) -> HostErrorWire {
    HostErrorWire {
        code: "unavailable",
        message: err.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::encode_key;

    #[test]
    fn encode_key_escapes_delimiters_and_controls() {
        let a = vec![Segment {
            name: "a".into(),
            id: Some("b/c".into()),
            attempt: None,
        }];
        let b = vec![
            Segment {
                name: "a#b".into(),
                id: None,
                attempt: None,
            },
            Segment {
                name: "c".into(),
                id: None,
                attempt: None,
            },
        ];
        assert_ne!(encode_key(&a), encode_key(&b));
        assert_eq!(encode_key(&a), "a#b%2Fc");
        assert_eq!(encode_key(&b), "a%23b/c");
    }

    #[test]
    fn validate_renderer_append_blocks_forged_kinds_foreign_keys_and_missing_answers() {
        let valid_key = vec![Segment {
            name: "j1".into(),
            id: None,
            attempt: None,
        }];
        let err = validate_renderer_append(
            "j1",
            &[AppendEntry {
                key: valid_key.clone(),
                kind: "turn".into(),
                payload: json!({}),
                answers: None,
            }],
        )
        .expect_err("host-owned kind must be rejected");
        assert_eq!(err.code, "invalid");

        let err = validate_renderer_append(
            "j1",
            &[AppendEntry {
                key: vec![Segment {
                    name: "other".into(),
                    id: None,
                    attempt: None,
                }],
                kind: "read".into(),
                payload: json!({}),
                answers: None,
            }],
        )
        .expect_err("foreign root key must be rejected");
        assert_eq!(err.code, "invalid");

        let err = validate_renderer_append(
            "j1",
            &[AppendEntry {
                key: valid_key,
                kind: "delivery".into(),
                payload: json!({}),
                answers: None,
            }],
        )
        .expect_err("delivery without answers must be rejected");
        assert_eq!(err.code, "invalid");
    }

    #[tokio::test]
    async fn close_rejects_stale_epoch_after_reclaim() {
        let mut suffix = [0_u8; 8];
        getrandom::fill(&mut suffix).expect("random suffix");
        let dir = std::env::temp_dir().join(format!(
            "atomic-host-close-test-{:x}",
            u64::from_ne_bytes(suffix)
        ));
        let db_path = dir.join("host.sqlite");
        let host = AtomicHost::open(HostConfig {
            db_path,
            ..Default::default()
        })
        .await
        .expect("open AtomicHost");

        host.dispatch(
            "createJournal",
            json!({"journal": "j-close", "durable": true}),
            None,
        )
        .await
        .expect("create journal");
        let c1 = host
            .dispatch(
                "claim",
                json!({"journal": "j-close", "worker": "w1", "ttlMs": 60000}),
                None,
            )
            .await
            .expect("first claim");
        let c2 = host
            .dispatch(
                "claim",
                json!({"journal": "j-close", "worker": "w2", "ttlMs": 60000}),
                None,
            )
            .await
            .expect("second claim");
        assert_eq!(c1["epoch"], 1);
        assert_eq!(c2["epoch"], 2);

        let err = host
            .dispatch(
                "close",
                json!({"journal": "j-close", "epoch": 1, "status": "done", "result": "stale"}),
                None,
            )
            .await
            .expect_err("stale epoch close must fail");
        assert_eq!(err.code, "stale-epoch");

        host.dispatch(
            "close",
            json!({"journal": "j-close", "epoch": 2, "status": "done", "result": "ok"}),
            None,
        )
        .await
        .expect("current epoch close succeeds");

        host.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
