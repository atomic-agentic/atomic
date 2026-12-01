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
use crate::protocol::{
    AgentSpec, AppendEntry, HostErrorWire, HostEvent, Segment, TurnRequest, encode_key,
};
use anyhow::{Context, Result};
use atomic_durable::{
    DEFAULT_VERSION, Database, DurableError, DurableRuntime, Durare, Param, StepRecord,
    WorkflowContext,
    renderer_journal::{APPEND_OPERATION, Projection},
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

/// Configuration for opening an [`AtomicHost`] backed by SQLite `Durare`.
#[derive(Clone, Debug, Default)]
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

fn random_receipt() -> String {
    let mut bytes = [0_u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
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
                    let current_epoch = tx
                        .query_opt(
                            "SELECT epoch FROM atomic_host_claims WHERE journal = ?",
                            &[Param::Text(run_id.clone())],
                        )
                        .await?
                        .map(|row| row.int("epoch"))
                        .transpose()?;

                    if current_epoch != Some(req.epoch) {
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
                                            p["answers"] == entry["answers"]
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

/// Process-wide Atomic Host backed by `atomic-durable::Durare` on SQLite.
pub struct AtomicHost {
    config: HostConfig,
    durare: Arc<Durare>,
    http: reqwest::Client,
    in_flight: Mutex<HashMap<String, CancellationToken>>,
    events: broadcast::Sender<HostEvent>,
}

impl AtomicHost {
    /// Opens the SQLite `Durare` store, registers the durable journal workflow, launches
    /// `Durare`, and automatically recovers any pending journals left by a prior crash.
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

        let recovered = durare
            .recover()
            .await
            .map_err(|e| anyhow::anyhow!("recover pending Durare workflows: {e}"))?;
        if recovered > 0 {
            eprintln!("atomic-host: Durare recovered {recovered} pending journal workflow(s)");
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
            events,
        }))
    }

    /// Subscribes to asynchronous [`HostEvent`] notifications emitted by this host.
    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.events.subscribe()
    }

    /// Immediately cancels an in-flight turn identified by `call_id`.
    pub fn cancel(&self, call_id: &str) -> bool {
        if let Some(token) = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(call_id)
        {
            token.cancel();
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
            .map(|(_, t)| t)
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
                        "SELECT epoch FROM atomic_host_claims WHERE journal = ?",
                        &[Param::Text(j)],
                    )
                    .await?
                    .map(|row| row.int("epoch"))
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
            Some(cur) if cur != epoch => Err(HostErrorWire {
                code: "stale-epoch",
                message: format!("Stale epoch {epoch} for journal {journal} (current: {cur})"),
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
                let epoch = self
                    .durare
                    .control_transaction(move |mut tx| {
                        let j_row = j_row.clone();
                        Box::pin(async move {
                            let existing = tx
                                .query_opt(
                                    "SELECT epoch FROM atomic_host_claims WHERE journal = ?",
                                    &[Param::Text(j_row.clone())],
                                )
                                .await?
                                .map(|row| row.int("epoch"))
                                .transpose()?;
                            let Some(cur) = existing else {
                                return Err(DurableError::Failed(format!(
                                    "Journal {j_row} does not exist"
                                )));
                            };
                            let next = cur + 1;
                            tx.execute(
                                "UPDATE atomic_host_claims SET epoch = ? WHERE journal = ?",
                                &[Param::Int(next), Param::Text(j_row)],
                            )
                            .await?;
                            Ok(next)
                        })
                    })
                    .await
                    .map_err(|e| HostErrorWire {
                        code: "not-found",
                        message: e.to_string(),
                    })?;

                Ok(json!({ "status": "held", "epoch": epoch }))
            }
            "append" => {
                let journal = require_str(&params, "journal")?;
                let epoch = require_i64(&params, "epoch")?;
                let entries: Vec<AppendEntry> =
                    serde_json::from_value(params["entries"].clone()).map_err(invalid)?;
                let recorded = self.append_entries(journal, epoch, entries).await?;
                Ok(json!({ "entries": recorded }))
            }
            "fold" => {
                let journal = require_str(&params, "journal")?;
                let epoch = require_i64(&params, "epoch")?;
                self.check_epoch(journal, epoch).await?;
                let after = params.get("after").and_then(Value::as_u64).unwrap_or(0);
                let projection = self.project(journal).await?;
                let entries: Vec<&Value> = projection
                    .entries()
                    .iter()
                    .filter(|e| e["seq"].as_u64().unwrap_or(0) > after)
                    .collect();
                Ok(json!({
                    "journal": journal,
                    "epoch": epoch,
                    "head": projection.head(),
                    "entries": entries,
                }))
            }
            "turn" => {
                let req: TurnRequest = serde_json::from_value(params).map_err(invalid)?;
                let token = CancellationToken::new();
                let cid = call_id
                    .or_else(|| req.call_id.clone())
                    .unwrap_or_else(random_receipt);
                self.in_flight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(cid.clone(), token.clone());
                let res = self.run_turn(req, token).await;
                self.in_flight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&cid);
                res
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
                self.check_epoch(&journal, epoch).await?;
                let status = params
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("done")
                    .to_owned();
                let result_json = params
                    .get("result")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "null".into());
                self.durare
                    .control_transaction(move |mut tx| {
                        let journal = journal.clone();
                        let status = status.clone();
                        let result_json = result_json.clone();
                        Box::pin(async move {
                            tx.execute(
                                "UPDATE atomic_host_claims SET status = ?, result = ? WHERE journal = ?",
                                &[
                                    Param::Text(status),
                                    Param::Text(result_json),
                                    Param::Text(journal),
                                ],
                            )
                            .await?;
                            Ok(())
                        })
                    })
                    .await
                    .map_err(unavailable)?;
                Ok(Value::Null)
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

    async fn append_entries(
        &self,
        journal: &str,
        epoch: i64,
        entries: Vec<AppendEntry>,
    ) -> std::result::Result<Vec<Value>, HostErrorWire> {
        self.check_epoch(journal, epoch).await?;
        let receipt = random_receipt();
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
        self.check_epoch(&req.journal, req.epoch).await?;

        let target_key = encode_key(&req.key);
        let projection = self.project(&req.journal).await?;
        let already_recorded = projection.entries().iter().any(|e| {
            e["kind"] == "turn"
                && serde_json::from_value::<Vec<Segment>>(e["key"].clone())
                    .map(|k| encode_key(&k) == target_key)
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
                    cancel,
                )
                .await
                .map_err(unavailable)?;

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

                self.append_entries(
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
