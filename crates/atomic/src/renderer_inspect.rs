// SPDX-License-Identifier: Apache-2.0

//! Display fields from a project's committed renderer journal. Raw journal
//! payloads stay in the runtime, including the run's input and output.

use std::collections::{BTreeMap, VecDeque};

use atomic_durable::gate::{self, Gate, GateFilter};
use atomic_durable::renderer_journal::{APPEND_OPERATION, Projection, SNAPSHOT_OPERATION};
use atomic_durable::{DurableRuntime, Durare, Param, StepRecord};
use serde::Serialize;
use serde_json::Value;

const MAX_EVENTS: usize = 200;
const MAX_RELATED_RUNS: i64 = 20;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

#[derive(Serialize)]
pub(crate) struct Journal {
    work_item: Option<String>,
    through: u64,
    snapshot_through: Option<u64>,
    claim_changes: usize,
    earlier_events: usize,
    earlier_requests: usize,
    events: VecDeque<Event>,
    pending: Vec<Event>,
}

#[derive(Clone, Serialize)]
struct Event {
    sequence: u64,
    epoch: i64,
    kind: &'static str,
    scope: Option<String>,
    status: Option<&'static str>,
    thread: Option<String>,
    turn: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    gate: Option<GateLink>,
}

#[derive(Clone, Serialize)]
struct GateLink {
    id: String,
    resolved: bool,
}

pub(crate) async fn journal(
    rt: &Durare,
    run: &str,
    steps: &[StepRecord],
) -> anyhow::Result<Option<Journal>> {
    // The caller has already checked run ownership. Read the binding after
    // the steps, so a newer append can only put the binding ahead of this view.
    let id = run.to_owned();
    let binding = rt
        .read_transaction(move |mut tx| {
            let id = id.clone();
            Box::pin(async move {
                tx.query_opt(
                    "SELECT item_id, head FROM atomic_renderer_journal_heads WHERE run_id=?",
                    &[Param::Text(id)],
                )
                .await?
                .map(|row| Ok((row.text("item_id")?, row.int("head")?)))
                .transpose()
            })
        })
        .await?;
    if binding.is_none()
        && !steps
            .iter()
            .any(|step| matches!(step.name.as_str(), APPEND_OPERATION | SNAPSHOT_OPERATION))
    {
        return Ok(None);
    }

    let projection = Projection::from_steps(run, steps, APPEND_OPERATION)
        .map_err(|_| anyhow::anyhow!("could not read the renderer journal's committed entries"))?;
    let (work_item, bound_through) = binding.map_or((None, 0), |(item, head)| (Some(item), head));
    anyhow::ensure!(
        u64::try_from(bound_through).is_ok_and(|head| head >= projection.head()),
        "the renderer journal entries exceed its committed head"
    );
    let gates = gate::gates(
        rt,
        GateFilter {
            open_only: false,
            run: Some(run.to_owned()),
        },
    )
    .await?;
    display(&projection, work_item, &gates).map(Some)
}

pub(crate) async fn runs_for_item(rt: &Durare, item: &str) -> anyhow::Result<Vec<String>> {
    let item = item.to_owned();
    let project = rt.project().unwrap_or_default().to_owned();
    Ok(rt
        .read_transaction(move |mut tx| {
            let (item, project) = (item.clone(), project.clone());
            Box::pin(async move {
                tx.query_all(
                    "SELECT j.run_id FROM atomic_renderer_journal_heads j \
                     JOIN atomic_run_projects p ON p.run_id=j.run_id \
                     WHERE j.item_id=? AND p.project=? ORDER BY j.run_id LIMIT ?",
                    &[
                        Param::Text(item),
                        Param::Text(project),
                        Param::Int(MAX_RELATED_RUNS),
                    ],
                )
                .await?
                .iter()
                .map(|row| row.text("run_id"))
                .collect()
            })
        })
        .await?)
}

fn display(
    projection: &Projection,
    work_item: Option<String>,
    gates: &[Gate],
) -> anyhow::Result<Journal> {
    let mut events = VecDeque::new();
    let mut pending = BTreeMap::new();
    let mut earlier_events = 0;
    let mut claim_changes = 0;
    let mut previous_epoch = None;
    for entry in projection.entries() {
        let epoch = entry["epoch"]
            .as_i64()
            .filter(|value| {
                *value > 0 && u64::try_from(*value).is_ok_and(|n| n <= MAX_SAFE_INTEGER)
            })
            .ok_or_else(|| anyhow::anyhow!("invalid claim epoch in the renderer journal"))?;
        if let Some(previous) = previous_epoch {
            anyhow::ensure!(
                epoch >= previous,
                "claim epochs went backwards in the renderer journal"
            );
            claim_changes += usize::from(epoch != previous);
        }
        previous_epoch = Some(epoch);
        let Some(kind) = kind(entry) else {
            continue;
        };
        let payload = &entry["payload"];
        let mut event = Event {
            sequence: entry["seq"]
                .as_u64()
                .expect("the projection checked the sequence"),
            epoch,
            kind,
            scope: scope(entry),
            status: status(&payload["status"]),
            thread: None,
            turn: None,
            input_tokens: None,
            output_tokens: None,
            gate: None,
        };
        match kind {
            "turn" => {
                event.thread = text(&payload["threadId"]);
                event.turn = text(&payload["turnId"]);
                event.input_tokens = tokens(&payload["usage"]["inputTokens"]);
                event.output_tokens = tokens(&payload["usage"]["outputTokens"]);
            }
            "ask" | "proposal" => {
                event.gate = payload["gateId"].as_str().and_then(|id| {
                    gates
                        .iter()
                        .find(|gate| gate.id == id)
                        .map(|gate| GateLink {
                            id: gate.id.clone(),
                            resolved: gate.resolution.is_some(),
                        })
                });
                pending.insert(entry["key"].to_string(), event.clone());
            }
            "outcome" => {
                pending.remove(&entry["key"].to_string());
            }
            _ => {}
        }
        if events.len() == MAX_EVENTS {
            events.pop_front();
            earlier_events += 1;
        }
        events.push_back(event);
    }
    let mut pending: Vec<_> = pending.into_values().collect();
    pending.sort_by_key(|event| event.sequence);
    let earlier_requests = pending.len().saturating_sub(MAX_EVENTS);
    pending.drain(..earlier_requests);
    Ok(Journal {
        work_item,
        through: projection.head(),
        snapshot_through: projection.snapshot_up_to(),
        claim_changes,
        earlier_events,
        earlier_requests,
        events,
        pending,
    })
}

fn kind(entry: &Value) -> Option<&'static str> {
    Some(match entry["kind"].as_str()? {
        "turn" => "turn",
        "ask" => "ask",
        "proposal" => "proposal",
        "outcome" => "outcome",
        "signal" => "signal",
        "timer" => "timer",
        "settle" => "settle",
        _ => return None,
    })
}

fn status(value: &Value) -> Option<&'static str> {
    Some(match value.as_str()? {
        "completed" => "completed",
        "interrupted" => "interrupted",
        "done" => "done",
        "failed" => "failed",
        "cancelled" => "cancelled",
        "declined" => "declined",
        "timeout" => "timeout",
        "refused" => "refused",
        "withdrawn" => "withdrawn",
        "unknown" => "unknown",
        "out-of-budget" => "out-of-budget",
        _ => return None,
    })
}

fn scope(entry: &Value) -> Option<String> {
    let key = entry["key"].as_array()?;
    key.iter()
        .skip(1)
        .rev()
        .map(|part| &part["name"])
        .find(|name| name.as_str().is_some_and(|name| !name.starts_with('$')))
        .and_then(text)
}

fn text(value: &Value) -> Option<String> {
    let text = atomic_core::redact::text(value.as_str()?);
    Some(text.chars().filter(|c| !c.is_control()).take(120).collect())
}

fn tokens(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n <= MAX_SAFE_INTEGER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn display_bounds_the_window_and_preserves_earlier_waits() {
        let ask = json!({"journal":"r","seq":1,"epoch":1,"kind":"ask",
            "key":[{"name":"r"},{"name":"approval"}],"payload":{"question":"private"}});
        let mut entries = vec![json!({"entry":ask,"existing":false})];
        for index in 2..=(MAX_EVENTS + 4) {
            let turn = json!({"journal":"r","seq":index,"epoch":2,"kind":"turn",
                "key":[{"name":"r"},{"name":"$turn"}],"payload":{"status":"completed","output":"private"}});
            entries.push(json!({"entry":turn,"existing":false}));
        }
        let projection = Projection::from_steps(
            "r",
            &[StepRecord {
                step_id: 0,
                name: APPEND_OPERATION.into(),
                child_workflow_id: None,
                output: Some(json!({"entries":entries})),
                error: None,
                started_at: None,
                completed_at: None,
            }],
            APPEND_OPERATION,
        )
        .expect("the committed journal");
        let journal = display(&projection, None, &[]).expect("the display");
        assert_eq!(journal.events.len(), MAX_EVENTS);
        assert_eq!(journal.earlier_events, 4);
        assert_eq!(journal.claim_changes, 1);
        assert_eq!(journal.pending[0].sequence, 1);
        assert!(
            !serde_json::to_string(&journal)
                .expect("JSON")
                .contains("private")
        );
    }
}
