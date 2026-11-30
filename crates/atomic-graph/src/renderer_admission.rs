// SPDX-License-Identifier: Apache-2.0

//! Graph-fenced admission of frozen renderer turns through the existing usage ledger.

use atomic_durable::{
    DurableError, Param, Result, Tx,
    renderer_journal::Projection,
    usage::{GuardedAdmission, Ledger, Request},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{ops::ControlFlow, sync::Arc};

use crate::{
    renderer_lifecycle::{self, TurnState},
    store::Lease,
    transactional_claim,
};

const TURN_REQUEST: &str = "renderer-turn";

/// Advance the authority fence in the same transaction as a Durare append checkpoint.
/// The row holds only the committed cursor. Entries stay in the Durare journal.
pub async fn advance_journal_head(
    tx: &mut Tx<'_, '_>,
    lease: &Lease,
    run: &str,
    previous: u64,
    head: u64,
) -> Result<()> {
    let sequence =
        |seq| i64::try_from(seq).map_err(|_| invalid("renderer journal cursor is out of range"));
    let (previous, head) = (sequence(previous)?, sequence(head)?);
    if head <= previous {
        return Err(invalid("renderer journal head must advance"));
    }
    transactional_claim::validate_for_write(tx, lease).await?;
    if previous == 0 {
        tx.execute(
            "INSERT INTO atomic_renderer_journal_heads (run_id,item_id,head) VALUES (?,?,0) ON CONFLICT(run_id) DO NOTHING",
            &[text(run), text(&lease.item_id)],
        ).await?;
    }
    let changed = tx.execute(
        "UPDATE atomic_renderer_journal_heads SET head=? WHERE run_id=? AND item_id=? AND head=?",
        &[Param::Int(head), text(run), text(&lease.item_id), Param::Int(previous)],
    ).await?;
    if changed != 1 {
        return Err(invalid("the renderer journal cursor changed before append"));
    }
    Ok(())
}

/// A host-side refusal before ledger reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TurnDecline {
    /// Read Durare again. The supplied projection no longer has the committed head.
    Refold,
    /// The turn is paused by the command recorded at this sequence.
    Paused(u64),
    /// A terminal cancel addresses the turn's scope.
    Cancelled,
    /// This exact attempt already has an admission or a recorded outcome.
    Existing,
}

/// The host's current view of a single logical renderer turn attempt.
pub struct TurnAuthority {
    lease: Lease,
    run: String,
    projection: Projection,
    params: Value,
}

impl TurnAuthority {
    /// Bind the host's graph lease, Durare workflow and canonical projection to a renderer request.
    pub fn new(lease: Lease, run: String, projection: Projection, params: Value) -> Result<Self> {
        if projection.journal() != lease.item_id
            || params["journal"] != lease.item_id
            || params["epoch"] != lease.epoch
        {
            return Err(invalid("renderer turn does not match its graph lease"));
        }
        Ok(Self {
            lease,
            run,
            projection,
            params,
        })
    }

    /// Reserve one attempt in Atomic's usage ledger and return that reservation to its caller.
    /// Progress and settlement must use the returned attempt. An existing attempt must be
    /// reconciled without dispatching it again.
    pub async fn admit(
        self,
        ledger: &Ledger,
        mut request: Request,
    ) -> Result<GuardedAdmission<TurnDecline>> {
        if request.run != self.run
            || self.params["agent"]["model"].as_str() != Some(request.model.as_str())
        {
            return Err(invalid(
                "renderer turn does not match its usage scope or model",
            ));
        }
        let segments = self.params["key"]
            .as_array()
            .ok_or_else(|| invalid("missing renderer turn key"))?;
        // Segment field order on the wire must not create another logical attempt.
        let key: Vec<_> = segments
            .iter()
            .map(|segment| {
                (
                    segment["name"].as_str(),
                    segment["id"].as_str(),
                    segment["attempt"].as_u64(),
                )
            })
            .collect();
        let key = serde_json::to_string(&(&self.run, &self.lease.item_id, key))
            .map_err(|error| invalid(error.to_string()))?;
        let id = format!("{TURN_REQUEST}:{key}");
        request.id = id.clone();
        let authority = Arc::new(self);
        ledger
            .admit_guarded(request, move |tx| {
                let (authority, id) = (authority.clone(), id.clone());
                Box::pin(async move { authority.check(tx, &id).await })
            })
            .await
    }

    async fn check(&self, tx: &mut Tx<'_, '_>, id: &str) -> Result<ControlFlow<TurnDecline>> {
        transactional_claim::validate_for_write(tx, &self.lease).await?;
        let head = tx
            .query_opt(
                "SELECT head FROM atomic_renderer_journal_heads WHERE run_id=? AND item_id=?",
                &[text(&self.run), text(&self.lease.item_id)],
            )
            .await?;
        let head = head.map(|row| row.int("head")).transpose()?;
        if head.and_then(|head| u64::try_from(head).ok()) != Some(self.projection.head()) {
            return Ok(ControlFlow::Break(TurnDecline::Refold));
        }
        let key = &self.params["key"];
        let entries = self.projection.entries();
        match renderer_lifecycle::fold_commands(&self.lease.item_id, entries, key)? {
            TurnState::Ready => (),
            TurnState::Paused { command_seq } => {
                return Ok(ControlFlow::Break(TurnDecline::Paused(command_seq)));
            }
            TurnState::Cancelled => return Ok(ControlFlow::Break(TurnDecline::Cancelled)),
        }
        if entries
            .iter()
            .any(|entry| entry["kind"] == "turn" && &entry["key"] == key)
        {
            return Ok(ControlFlow::Break(TurnDecline::Existing));
        }
        if let Some(previous) = tx
            .query_opt(
                "SELECT kind FROM atomic_graph_requests WHERE request_id=?",
                &[text(id)],
            )
            .await?
        {
            if previous.text("kind")? != TURN_REQUEST {
                return Err(invalid("renderer turn request ID is occupied"));
            }
            return Ok(ControlFlow::Break(TurnDecline::Existing));
        }
        check_frozen_request(entries, &self.params)?;
        tx.execute(
            "INSERT INTO atomic_graph_requests (request_id,kind,value) VALUES (?,?,?)",
            &[text(id), text(TURN_REQUEST), text(&self.lease.acquisition)],
        )
        .await?;
        Ok(ControlFlow::Continue(()))
    }
}

fn check_frozen_request(entries: &[Value], params: &Value) -> Result<()> {
    let key = params["key"]
        .as_array()
        .ok_or_else(|| invalid("missing renderer turn key"))?;
    let (turn, scope) = key
        .split_last()
        .ok_or_else(|| invalid("missing renderer turn scope"))?;
    let mut earlier_turns = entries.iter().rev().filter(|entry| {
        entry["kind"] == "turn"
            && entry["key"].as_array().is_some_and(|entry_key| {
                entry_key.len() == key.len() && entry_key.starts_with(scope)
            })
    });
    let expected = next_turn(earlier_turns.clone().next())?;
    if renderer_lifecycle::turn_position(turn) != Some(expected) {
        return Err(invalid("renderer turn is not the next recorded attempt"));
    }
    let mut input = scope.to_vec();
    let mut input_segment = turn.clone();
    input_segment["name"] = json!("$input");
    input.push(input_segment);
    let mut thread = scope.to_vec();
    thread.push(json!({ "name": "$thread" }));
    let read = |key| {
        let key = Value::Array(key);
        entries
            .iter()
            .find(|entry| entry["kind"] == "read" && entry["key"] == key)
            .and_then(|entry| entry["payload"].get("value"))
    };
    let spec = read(thread).ok_or_else(|| invalid("renderer turn has no frozen policy"))?;
    let input = read(input).ok_or_else(|| invalid("renderer turn has no frozen input"))?;
    let anchor = earlier_turns.find(|entry| entry["payload"]["status"] == "completed").map(|entry| {
        let payload = &entry["payload"];
        if ["threadId", "turnId", "commit"].into_iter().any(|part| {
            payload[part].as_str().is_none_or(str::is_empty)
        }) {
            return Err(invalid("renderer turn has an incomplete recorded anchor"));
        }
        Ok(json!({ "threadId": payload["threadId"], "turnId": payload["turnId"], "commit": payload["commit"] }))
    }).transpose()?;

    if spec != &params["agent"]
        || input["input"].as_str() != params["input"].as_str()
        || input["input"].as_str().is_none()
        || input.get("after") != anchor.as_ref()
        || params.get("after") != anchor.as_ref()
        || input["reserveTokens"] != params["reserveTokens"]
    {
        return Err(invalid(
            "renderer turn does not match its frozen policy, input or recorded anchor",
        ));
    }
    check_context_hash(spec, input)?;
    Ok(())
}

fn check_context_hash(spec: &Value, input: &Value) -> Result<()> {
    let Some(recorded) = input.get("contextHash") else {
        return Ok(());
    };
    let instructions = spec["instructions"]
        .as_str()
        .ok_or_else(|| invalid("missing frozen instructions"))?;
    let submitted = input["input"]
        .as_str()
        .ok_or_else(|| invalid("missing frozen input"))?;
    let messages = json!([
        "atomal-renderer-context/1",
        ["developer", instructions],
        ["user", submitted]
    ]);
    let encoded = serde_json::to_vec(&messages).map_err(|error| invalid(error.to_string()))?;
    let computed = format!("sha256:{:x}", Sha256::digest(encoded));
    if recorded.as_str() != Some(computed.as_str()) {
        return Err(invalid(
            "renderer context fingerprint does not match the frozen turn",
        ));
    }
    Ok(())
}

fn next_turn(last: Option<&Value>) -> Result<(u64, u64)> {
    let Some(last) = last else {
        return Ok((1, 0));
    };
    let segment = last["key"].as_array().and_then(|key| key.last());
    let (number, attempt) = segment
        .and_then(renderer_lifecycle::turn_position)
        .ok_or_else(|| invalid("invalid recorded renderer turn position"))?;
    match last["payload"]["status"].as_str() {
        Some("completed") => Ok((number + 1, 0)),
        Some("failed" | "interrupted") => Ok((number, attempt + 1)),
        _ => Err(invalid("invalid recorded renderer turn outcome")),
    }
}

fn invalid(message: impl Into<String>) -> DurableError {
    DurableError::Failed(message.into())
}

fn text(value: &str) -> Param {
    Param::Text(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_renderer_message_fingerprint_and_legacy_inputs() {
        let spec = json!({ "instructions": "Use café.\n" });
        let mut input = json!({ "input": "工具\t\"quoted\"" });
        check_context_hash(&spec, &input).expect("accept a legacy input without a fingerprint");
        input["contextHash"] =
            json!("sha256:8513f62280c81fca53f8303b7e142a5fd1284993e96e99ed97825a55fa26ae7c");
        check_context_hash(&spec, &input).expect("verify the renderer's UTF-8 fingerprint");
        input["input"] = json!("different input");
        assert!(
            matches!(check_context_hash(&spec, &input), Err(DurableError::Failed(message))
            if message == "renderer context fingerprint does not match the frozen turn")
        );
    }

    #[test]
    fn only_the_recorded_successor_can_reserve() {
        let mut entries = vec![json!({
            "kind": "turn", "key": [{ "name": "bead" }, { "name": "agent" }, { "name": "$turn", "id": "1" }],
            "payload": { "status": "completed" },
        })];
        let mut params = json!({ "key": [{ "name": "bead" }, { "name": "agent" }, { "name": "$turn", "id": "3" }] });
        let refuse = |entries, params| {
            assert!(matches!(
                check_frozen_request(entries, params),
                Err(DurableError::Failed(message)) if message == "renderer turn is not the next recorded attempt"
            ));
        };
        refuse(&entries, &params);
        params["key"][2] = json!({ "name": "$turn", "id": "1", "attempt": 1 });
        refuse(&entries, &params);
        entries[0]["payload"]["status"] = json!("interrupted");
        assert_eq!(
            next_turn(entries.first()).expect("allow the recorded retry"),
            (1, 1)
        );
    }
}
