// SPDX-License-Identifier: Apache-2.0

//! Graph-fenced admission of frozen renderer turns through the existing usage ledger.

use atomic_durable::{
    DurableError, DurableRuntime, Param, Result, Tx,
    renderer_journal::Projection,
    usage::{GuardedAdmission, Ledger, Request},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{ops::ControlFlow, sync::Arc};

use crate::{
    renderer_lifecycle::{self, TurnState},
    store::Lease,
    transactional_claim,
};

const TURN_REQUEST: &str = "renderer-turn";

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum DispatchMarker {
    Reserved {
        acquisition: String,
    },
    MayHaveSent {
        acquisition: String,
        attempt: i64,
        thread_id: String,
        input_id: String,
    },
    ClosedBeforeSend {
        attempt: i64,
    },
    Observed {
        acquisition: String,
        observation: ObservedTurn,
    },
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    Interrupted {
        acquisition: String,
        observation: ObservedTurn,
        usage: (i64, i64),
    },
}

/// Evidence obtained by matching an input in the durable hosted transcript.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedTurn {
    /// The exact attempt in the existing ledger.
    pub attempt: i64,
    /// The hosted thread containing the matched input.
    pub thread_id: String,
    /// The opaque client input identity matched in that thread.
    pub input_id: String,
    /// The hosted turn that contains that input.
    pub turn_id: String,
}

impl ObservedTurn {
    fn is_complete(&self) -> bool {
        self.attempt > 0
            && !self.thread_id.is_empty()
            && !self.input_id.is_empty()
            && !self.turn_id.is_empty()
    }
}

/// Durable evidence a recovering holder can use before taking action on a turn.
#[derive(Debug, Eq, PartialEq)]
pub enum DispatchState {
    /// The reservation exists, and no transport handoff was authorized yet.
    Reserved,
    /// A handoff was authorized. Reconcile this identity with the hosted transcript.
    MayHaveSent {
        /// The attempt in the existing ledger.
        attempt: i64,
        /// The thread targeted by the submission.
        thread_id: String,
        /// The opaque client message identity submitted to that thread.
        input_id: String,
    },
    /// Dispatch was closed first. The identified attempt can finish its idempotent release.
    ClosedBeforeSend {
        /// The recorded, unused ledger attempt.
        attempt: i64,
    },
    /// The hosted transcript confirmed the input was received by this turn.
    Observed(ObservedTurn),
    /// The previous sender was verified reaped and the exact attempt was retired.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    Interrupted(ObservedTurn),
    /// The record lacks trustworthy handoff evidence, including older marker formats.
    Unknown,
}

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
#[derive(Clone)]
pub struct TurnAuthority {
    lease: Lease,
    run: String,
    projection: Arc<Projection>,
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
            projection: Arc::new(projection),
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
        let id = self.request_id()?;
        request.id = id.clone();
        let authority = Arc::new(self);
        ledger
            .admit_guarded(request, move |tx| {
                let (authority, id) = (authority.clone(), id.clone());
                Box::pin(async move { authority.check(tx, &id).await })
            })
            .await
    }

    /// Read the durable dispatch evidence under the current lease. This observation alone
    /// does not authorize releasing a reservation or sending another turn.
    pub async fn dispatch_state(
        &self,
        runtime: &impl DurableRuntime,
    ) -> Result<Option<DispatchState>> {
        let request = self.request_id()?;
        let lease = self.lease.clone();
        runtime
            .read_transaction(move |mut tx| {
                let (request, lease) = (request.clone(), lease.clone());
                Box::pin(async move {
                    transactional_claim::validate(&mut tx, &lease).await?;
                    let Some(row) = tx
                        .query_opt(
                            "SELECT value FROM atomic_graph_requests WHERE request_id=? AND kind=?",
                            &[text(&request), text(TURN_REQUEST)],
                        )
                        .await?
                    else {
                        return Ok(None);
                    };
                    Ok(Some(match serde_json::from_str(&row.text("value")?) {
                        Ok(DispatchMarker::Reserved { .. }) => DispatchState::Reserved,
                        Ok(DispatchMarker::MayHaveSent {
                            attempt,
                            thread_id,
                            input_id,
                            ..
                        }) if attempt > 0 && !thread_id.is_empty() && !input_id.is_empty() => {
                            DispatchState::MayHaveSent {
                                attempt,
                                thread_id,
                                input_id,
                            }
                        }
                        Ok(DispatchMarker::ClosedBeforeSend { attempt }) if attempt > 0 => {
                            DispatchState::ClosedBeforeSend { attempt }
                        }
                        Ok(DispatchMarker::Observed { observation, .. })
                            if observation.is_complete() =>
                        {
                            DispatchState::Observed(observation)
                        }
                        #[cfg(all(unix, feature = "cold-retry-spike"))]
                        Ok(DispatchMarker::Interrupted { observation, .. })
                            if observation.is_complete() =>
                        {
                            DispatchState::Interrupted(observation)
                        }
                        _ => DispatchState::Unknown,
                    }))
                })
            })
            .await
    }

    /// The stable usage request ID of this logical renderer turn.
    pub fn request_id(&self) -> Result<String> {
        self.request_id_for(&self.params["key"])
    }

    /// Authorize opening a retained fork at the completed anchor of this
    /// frozen renderer request. The fork opens before its new usage ticket
    /// exists, so authority comes from the live graph claim and old anchor.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub async fn authorize_recorded_fork(
        &self,
        runtime: &atomic_durable::Durare,
        thread_id: &str,
        turn_id: &str,
        input_id: &str,
    ) -> Result<()> {
        if [thread_id, turn_id, input_id]
            .into_iter()
            .any(str::is_empty)
        {
            return Err(invalid("recorded fork needs an exact hosted anchor"));
        }
        let authority = self.clone();
        let (thread_id, turn_id, input_id) = (
            thread_id.to_owned(),
            turn_id.to_owned(),
            input_id.to_owned(),
        );
        runtime
            .control_transaction(move |mut tx| {
                let (authority, thread_id, turn_id, input_id) = (
                    authority.clone(),
                    thread_id.clone(),
                    turn_id.clone(),
                    input_id.clone(),
                );
                Box::pin(async move {
                    if !matches!(
                        authority.current_state(&mut tx).await?,
                        Some(TurnState::Ready)
                    ) {
                        return Err(invalid(
                            "recorded fork needs a current ready renderer request",
                        ));
                    }
                    let completed =
                        check_frozen_request(authority.projection.entries(), &authority.params)?
                            .ok_or_else(|| {
                                invalid("recorded fork needs a completed renderer anchor")
                            })?;
                    authority.validate_interrupted_retry(&mut tx).await?;
                    let payload = &completed["payload"];
                    if payload["threadId"].as_str() != Some(thread_id.as_str())
                        || payload["turnId"].as_str() != Some(turn_id.as_str())
                        || payload["inputId"].as_str() != Some(input_id.as_str())
                    {
                        return Err(invalid(
                            "recorded fork differs from the completed renderer anchor",
                        ));
                    }
                    let request = authority.request_id_for(&completed["key"])?;
                    let marker = read_dispatch_marker(&mut tx, &request).await?;
                    let exact_handoff = match marker.as_deref().map(serde_json::from_str) {
                        Some(Ok(DispatchMarker::MayHaveSent {
                            acquisition,
                            attempt,
                            thread_id: thread,
                            input_id: input,
                        })) => {
                            !acquisition.is_empty()
                                && attempt > 0
                                && thread == thread_id
                                && input == input_id
                        }
                        Some(Ok(DispatchMarker::Observed {
                            acquisition,
                            observation,
                        })) => {
                            !acquisition.is_empty()
                                && observation.is_complete()
                                && observation.thread_id == thread_id
                                && observation.turn_id == turn_id
                                && observation.input_id == input_id
                        }
                        _ => false,
                    };
                    if !exact_handoff {
                        return Err(invalid(
                            "recorded fork has no matching durable hosted input",
                        ));
                    }
                    Ok(())
                })
            })
            .await
    }

    fn request_id_for(&self, key: &Value) -> Result<String> {
        let segments = key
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
        Ok(format!("{TURN_REQUEST}:{key}"))
    }

    /// Record an independent hosted transcript observation under the current lease.
    /// The host must supply the exact matched input and turn ID. A match advances
    /// only the dispatch marker. A missing or conflicting match leaves it alone.
    /// Repeating the same observation succeeds without changing the ledger.
    pub async fn record_observed_turn(
        &self,
        runtime: &impl DurableRuntime,
        request: &str,
        observation: &ObservedTurn,
    ) -> Result<bool> {
        if self.request_id()? != request || !observation.is_complete() {
            return Err(invalid(
                "hosted observation does not identify this renderer turn",
            ));
        }
        let (lease, request, observation) =
            (self.lease.clone(), request.to_owned(), observation.clone());
        runtime.control_transaction(move |mut tx| {
            let (lease, request, observation) = (lease.clone(), request.clone(), observation.clone());
            Box::pin(async move {
                // Reconciliation records an earlier handoff, even if a later
                // control command would prevent a new dispatch.
                transactional_claim::validate_for_write(&mut tx, &lease).await?;
                let Some(row) = tx.query_opt(
                    "SELECT value FROM atomic_graph_requests WHERE request_id=? AND kind=?",
                    &[text(&request), text(TURN_REQUEST)],
                ).await? else { return Ok(false); };
                let before = row.text("value")?;
                let acquisition = match serde_json::from_str::<DispatchMarker>(&before) {
                    Ok(DispatchMarker::MayHaveSent { acquisition, attempt, thread_id, input_id })
                        if attempt == observation.attempt
                            && thread_id == observation.thread_id
                            && input_id == observation.input_id => acquisition,
                    Ok(DispatchMarker::Observed { observation: observed, .. }) => {
                        return Ok(observed == observation);
                    }
                    _ => return Ok(false),
                };
                let after = serde_json::to_string(&DispatchMarker::Observed { acquisition, observation })
                    .map_err(|error| invalid(error.to_string()))?;
                let changed = tx.execute(
                    "UPDATE atomic_graph_requests SET value=? WHERE request_id=? AND kind=? AND value=?",
                    &[text(&after), text(&request), text(TURN_REQUEST), text(&before)],
                ).await?;
                if changed != 1 {
                    return Err(invalid("renderer turn dispatch observation changed"));
                }
                Ok(true)
            })
        }).await
    }

    /// Seal one exact interrupted dispatch and settle its charge under the replacement claim.
    /// The supervisor must associate `proof` with the process and private hosted transcript of
    /// `previous`. The seal survives a loss before the caller commits the returned journal entry.
    /// Neither a new lease nor an absent transcript authorizes this transition.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub async fn retire_interrupted(
        &self,
        runtime: &impl DurableRuntime,
        previous: &Lease,
        attempt: i64,
        proof: &atomic_core::testing::VerifiedInterruptedTurn,
    ) -> Result<Option<Value>> {
        self.seal_interruption(
            runtime,
            previous,
            &ObservedTurn {
                attempt,
                thread_id: proof.thread_id().to_owned(),
                input_id: proof.input_id().to_owned(),
                turn_id: proof.turn_id().to_owned(),
            },
        )
        .await
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn seal_interruption(
        &self,
        runtime: &impl DurableRuntime,
        previous: &Lease,
        observation: &ObservedTurn,
    ) -> Result<Option<Value>> {
        if !observation.is_complete()
            || previous.item_id != self.lease.item_id
            || previous.epoch >= self.lease.epoch
            || previous.acquisition.is_empty()
            || previous.acquisition == self.lease.acquisition
        {
            return Ok(None);
        }
        let authority = self.clone();
        let previous = previous.acquisition.clone();
        let observation = observation.clone();
        let ledger = runtime.ledger();
        runtime.control_transaction(move |mut tx| {
            let (authority, previous, observation, ledger) =
                (authority.clone(), previous.clone(), observation.clone(), ledger.clone());
            Box::pin(async move {
                if !authority.interruption_pending(&mut tx).await? {
                    return Ok(None);
                }
                let request = authority.request_id()?;
                let Some(before) = read_dispatch_marker(&mut tx, &request).await? else {
                    return Ok(None);
                };
                let Ok(marker) = serde_json::from_str(&before) else {
                    return Ok(None);
                };
                match marker {
                    DispatchMarker::MayHaveSent { acquisition, attempt, thread_id, input_id }
                        if acquisition == previous
                            && attempt == observation.attempt
                            && thread_id == observation.thread_id
                            && input_id == observation.input_id => (),
                    DispatchMarker::Observed { acquisition, observation: earlier }
                        if acquisition == previous && earlier == observation => (),
                    DispatchMarker::Interrupted { acquisition, observation: earlier, usage }
                        if acquisition == previous && earlier == observation
                            && Ledger::lock_retired_interruption(&mut tx, &authority.run, &request, observation.attempt).await? =>
                    {
                        return authority.interruption_entry_for(&authority.params["key"], &observation, usage).map(Some);
                    }
                    _ => return Ok(None),
                }
                let Some(usage) = ledger.retire_reaped_attempt_in(&mut tx, &authority.run, &request, observation.attempt).await? else {
                    return Ok(None);
                };
                let entry = authority.interruption_entry_for(&authority.params["key"], &observation, usage)?;
                let after = serde_json::to_string(&DispatchMarker::Interrupted {
                    acquisition: previous,
                    observation,
                    usage,
                }).map_err(|error| invalid(error.to_string()))?;
                let changed = tx.execute(
                    "UPDATE atomic_graph_requests SET value=? WHERE request_id=? AND kind=? AND value=?",
                    &[text(&after), text(&request), text(TURN_REQUEST), text(&before)],
                ).await?;
                if changed != 1 {
                    return Err(invalid("renderer interrupt seal changed"));
                }
                Ok(Some(entry))
            })
        }).await
    }

    /// Recover the canonical journal entry after a host loss between sealing the old dispatch
    /// and appending its interruption to Durare. Appending still requires the current lease.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub async fn interrupted_entry(&self, runtime: &impl DurableRuntime) -> Result<Option<Value>> {
        let authority = self.clone();
        runtime
            .control_transaction(move |mut tx| {
                let authority = authority.clone();
                Box::pin(async move {
                    if !authority.interruption_pending(&mut tx).await? {
                        return Ok(None);
                    }
                    let request = authority.request_id()?;
                    let Some(seal) = read_dispatch_marker(&mut tx, &request).await? else {
                        return Ok(None);
                    };
                    let Ok(DispatchMarker::Interrupted {
                        acquisition,
                        observation,
                        usage,
                    }) = serde_json::from_str(&seal)
                    else {
                        return Ok(None);
                    };
                    if acquisition == authority.lease.acquisition
                        || !observation.is_complete()
                        || !Ledger::lock_retired_interruption(
                            &mut tx,
                            &authority.run,
                            &request,
                            observation.attempt,
                        )
                        .await?
                    {
                        return Ok(None);
                    }
                    authority
                        .interruption_entry_for(&authority.params["key"], &observation, usage)
                        .map(Some)
                })
            })
            .await
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn interruption_pending(&self, tx: &mut Tx<'_, '_>) -> Result<bool> {
        if !matches!(self.current_state(tx).await?, Some(TurnState::Ready))
            || self
                .projection
                .entries()
                .iter()
                .any(|entry| entry["kind"] == "turn" && entry["key"] == self.params["key"])
        {
            return Ok(false);
        }
        let _ = check_frozen_request(self.projection.entries(), &self.params)?;
        Ok(true)
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn interruption_entry_for(
        &self,
        key: &Value,
        observation: &ObservedTurn,
        usage: (i64, i64),
    ) -> Result<Value> {
        let base = self.params["after"]["commit"]
            .as_str()
            .filter(|commit| !commit.is_empty())
            .ok_or_else(|| invalid("an interrupted retry needs a completed anchor"))?;
        Ok(json!({"key": key, "kind": "turn", "payload": {
            "status": "interrupted", "threadId": observation.thread_id, "turnId": observation.turn_id,
            "baseCommit": base, "commit": base, "output": null,
            "usage": {"inputTokens": usage.0, "outputTokens": usage.1},
        }}))
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn validate_interrupted_retry(&self, tx: &mut Tx<'_, '_>) -> Result<()> {
        let entries = self.projection.entries();
        let Some((_, scope)) = self.params["key"]
            .as_array()
            .and_then(|key| key.split_last())
        else {
            return Err(invalid("missing renderer turn scope"));
        };
        let previous = entries.iter().rev().find(|entry| {
            entry["kind"] == "turn"
                && entry["key"]
                    .as_array()
                    .is_some_and(|key| key.len() == scope.len() + 1 && key.starts_with(scope))
        });
        let Some(previous) = previous.filter(|turn| turn["payload"]["status"] == "interrupted")
        else {
            return Ok(());
        };
        let _ = check_frozen_request(entries, &self.params)?;
        let key = &previous["key"];
        let original_input = frozen_input(entries, key)
            .ok_or_else(|| invalid("interrupted renderer turn has no frozen input"))?;
        if original_input["input"] != self.params["input"]
            || original_input.get("after") != self.params.get("after")
        {
            return Err(invalid(
                "retry changed the interrupted turn's frozen input or anchor",
            ));
        }
        let request = self.request_id_for(key)?;
        let seal = read_dispatch_marker(tx, &request)
            .await?
            .ok_or_else(|| invalid("interrupted renderer turn has no sealed dispatch"))?;
        let Ok(DispatchMarker::Interrupted {
            acquisition,
            observation,
            usage,
        }) = serde_json::from_str(&seal)
        else {
            return Err(invalid("interrupted renderer turn has no sealed dispatch"));
        };
        if acquisition == self.lease.acquisition
            || !observation.is_complete()
            || previous["payload"]
                != self.interruption_entry_for(key, &observation, usage)?["payload"]
            || !Ledger::lock_retired_interruption(tx, &self.run, &request, observation.attempt)
                .await?
        {
            return Err(invalid(
                "interrupted renderer result differs from its sealed dispatch",
            ));
        }
        Ok(())
    }

    /// Close dispatch before releasing the exact unused ticket. Repeating after a crash
    /// between the two transactions finishes the same release. A marker that could have
    /// sent input is left for hosted transcript reconciliation.
    pub async fn release_undispatched(
        &self,
        runtime: &impl DurableRuntime,
        request: &str,
        attempt: i64,
    ) -> Result<bool> {
        if self.request_id()? != request || attempt <= 0 {
            return Err(invalid("renderer release does not match its reservation"));
        }
        let authority = self.clone();
        let owned_request = request.to_owned();
        let unused = runtime.control_transaction(move |mut tx| {
            let (authority, request) = (authority.clone(), owned_request.clone());
            Box::pin(async move {
                transactional_claim::validate_for_write(&mut tx, &authority.lease).await?;
                let Some(row) = tx.query_opt(
                    "SELECT value FROM atomic_graph_requests WHERE request_id=? AND kind=?",
                    &[text(&request), text(TURN_REQUEST)],
                ).await? else { return Ok(false); };
                let before = row.text("value")?;
                match serde_json::from_str::<DispatchMarker>(&before) {
                    Ok(DispatchMarker::ClosedBeforeSend { attempt: closed }) => return Ok(closed == attempt),
                    Ok(DispatchMarker::Reserved { .. }) => (),
                    _ => return Ok(false), // A possible send needs transcript reconciliation.
                }
                if !Ledger::lock_releasable_reservation(&mut tx, &authority.run, &request, attempt).await? {
                    return Ok(false);
                }
                let after = serde_json::to_string(&DispatchMarker::ClosedBeforeSend { attempt })
                    .map_err(|error| invalid(error.to_string()))?;
                let changed = tx.execute(
                    "UPDATE atomic_graph_requests SET value=? WHERE request_id=? AND kind=? AND value=?",
                    &[text(&after), text(&request), text(TURN_REQUEST), text(&before)],
                ).await?;
                if changed != 1 {
                    return Err(invalid("renderer turn dispatch reservation changed"));
                }
                Ok(true)
            })
        }).await?;
        if unused {
            runtime.ledger().release(request, attempt).await?;
        }
        Ok(unused)
    }

    /// Persist the exact hosted turn identity before handing it to transport.
    /// A possible submission remains fenced even if the process dies before its reply.
    /// Only the same live sender may retry a call the transport proved it never sent.
    /// A typed decline leaves the handoff untouched and lets the caller refold or wait.
    pub async fn begin_dispatch(
        &self,
        runtime: &impl DurableRuntime,
        request: &str,
        attempt: i64,
        thread_id: &str,
        input_id: &str,
        known_unsent_retry: bool,
    ) -> Result<Option<TurnDecline>> {
        self.fence_dispatch(
            runtime,
            request,
            attempt,
            thread_id,
            input_id,
            known_unsent_retry,
        )
        .await
    }

    /// Revalidate the exact persisted handoff at managed-server handling time.
    /// This rereads the current claim, command cursor and live reservation in
    /// one control transaction. It leaves the recorded possible send intact.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub async fn validate_pending_dispatch(
        &self,
        runtime: &impl DurableRuntime,
        request: &str,
        attempt: i64,
        thread_id: &str,
        input_id: &str,
    ) -> Result<Option<TurnDecline>> {
        self.fence_dispatch(runtime, request, attempt, thread_id, input_id, true)
            .await
    }

    async fn fence_dispatch(
        &self,
        runtime: &impl DurableRuntime,
        request: &str,
        attempt: i64,
        thread_id: &str,
        input_id: &str,
        require_pending: bool,
    ) -> Result<Option<TurnDecline>> {
        if self.request_id()? != request
            || attempt <= 0
            || thread_id.is_empty()
            || input_id.is_empty()
        {
            return Err(invalid(
                "renderer turn dispatch does not match its reservation",
            ));
        }
        let authority = self.clone();
        let (request, thread_id, input_id) = (
            request.to_owned(),
            thread_id.to_owned(),
            input_id.to_owned(),
        );
        runtime.control_transaction(move |mut tx| {
            let (authority, request, thread_id, input_id) =
                (authority.clone(), request.clone(), thread_id.clone(), input_id.clone());
            Box::pin(async move {
                match authority.current_state(&mut tx).await? {
                    None => return Ok(Some(TurnDecline::Refold)),
                    Some(TurnState::Paused { command_seq }) => return Ok(Some(TurnDecline::Paused(command_seq))),
                    Some(TurnState::Cancelled) => return Ok(Some(TurnDecline::Cancelled)),
                    Some(TurnState::Ready) => (),
                }
                #[cfg(all(unix, feature = "cold-retry-spike"))]
                authority.validate_interrupted_retry(&mut tx).await?;
                let row = tx.query_opt(
                    "SELECT value FROM atomic_graph_requests WHERE request_id=? AND kind=?",
                    &[text(&request), text(TURN_REQUEST)],
                ).await?.ok_or_else(|| invalid("no reserved renderer turn dispatch"))?;
                let before = row.text("value")?;
                let marker: DispatchMarker = serde_json::from_str(&before)
                    .map_err(|_| invalid("renderer turn has an unknown dispatch state"))?;
                let acquisition = authority.lease.acquisition.clone();
                let after = DispatchMarker::MayHaveSent { acquisition: acquisition.clone(), attempt, thread_id, input_id };
                if (require_pending && marker != after)
                    || (!require_pending && marker != (DispatchMarker::Reserved { acquisition }))
                {
                    return Err(invalid("renderer turn already crossed or lost its dispatch reservation"));
                }
                let reservation_live = Ledger::lock_active_reservation(&mut tx, &authority.run, &request, attempt).await?;
                if !reservation_live {
                    return Err(invalid("renderer turn has no live dispatch reservation"));
                }
                if require_pending {
                    return Ok(None);
                }
                let after = serde_json::to_string(&after).map_err(|error| invalid(error.to_string()))?;
                let changed = tx.execute(
                    "UPDATE atomic_graph_requests SET value=? WHERE request_id=? AND kind=? AND value=?",
                    &[text(&after), text(&request), text(TURN_REQUEST), text(&before)],
                ).await?;
                if changed != 1 {
                    return Err(invalid("renderer turn dispatch reservation changed"));
                }
                Ok(None)
            })
        }).await
    }

    async fn current_state(&self, tx: &mut Tx<'_, '_>) -> Result<Option<TurnState>> {
        transactional_claim::validate_for_write(tx, &self.lease).await?;
        let head = tx
            .query_opt(
                "SELECT head FROM atomic_renderer_journal_heads WHERE run_id=? AND item_id=?",
                &[text(&self.run), text(&self.lease.item_id)],
            )
            .await?;
        let head = head.map(|row| row.int("head")).transpose()?;
        if head.and_then(|head| u64::try_from(head).ok()) != Some(self.projection.head()) {
            return Ok(None);
        }
        Ok(Some(renderer_lifecycle::fold_commands(
            &self.lease.item_id,
            self.projection.entries(),
            &self.params["key"],
        )?))
    }

    async fn check(&self, tx: &mut Tx<'_, '_>, id: &str) -> Result<ControlFlow<TurnDecline>> {
        match self.current_state(tx).await? {
            None => return Ok(ControlFlow::Break(TurnDecline::Refold)),
            Some(TurnState::Ready) => (),
            Some(TurnState::Paused { command_seq }) => {
                return Ok(ControlFlow::Break(TurnDecline::Paused(command_seq)));
            }
            Some(TurnState::Cancelled) => return Ok(ControlFlow::Break(TurnDecline::Cancelled)),
        }
        let key = &self.params["key"];
        let entries = self.projection.entries();
        if entries
            .iter()
            .any(|entry| entry["kind"] == "turn" && &entry["key"] == key)
        {
            return Ok(ControlFlow::Break(TurnDecline::Existing));
        }
        let previous = if let Some(previous) = tx
            .query_opt(
                "SELECT kind,value FROM atomic_graph_requests WHERE request_id=?",
                &[text(id)],
            )
            .await?
        {
            if previous.text("kind")? != TURN_REQUEST {
                return Err(invalid("renderer turn request ID is occupied"));
            }
            let before = previous.text("value")?;
            let Ok(DispatchMarker::ClosedBeforeSend { attempt }) = serde_json::from_str(&before)
            else {
                return Ok(ControlFlow::Break(TurnDecline::Existing));
            };
            if !Ledger::lock_released_reservation(tx, &self.run, id, attempt).await? {
                return Ok(ControlFlow::Break(TurnDecline::Existing));
            }
            Some(before)
        } else {
            None
        };
        let _ = check_frozen_request(entries, &self.params)?;
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        self.validate_interrupted_retry(tx).await?;
        let marker = serde_json::to_string(&DispatchMarker::Reserved {
            acquisition: self.lease.acquisition.clone(),
        })
        .map_err(|error| invalid(error.to_string()))?;
        match previous {
            None => {
                tx.execute(
                    "INSERT INTO atomic_graph_requests (request_id,kind,value) VALUES (?,?,?)",
                    &[text(id), text(TURN_REQUEST), text(&marker)],
                )
                .await?;
            }
            Some(before) => {
                let changed = tx.execute(
                    "UPDATE atomic_graph_requests SET value=? WHERE request_id=? AND kind=? AND value=?",
                    &[text(&marker), text(id), text(TURN_REQUEST), text(&before)],
                ).await?;
                if changed != 1 {
                    return Err(invalid("renderer turn dispatch reservation changed"));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
async fn read_dispatch_marker(tx: &mut Tx<'_, '_>, request: &str) -> Result<Option<String>> {
    tx.query_opt(
        "SELECT value FROM atomic_graph_requests WHERE request_id=? AND kind=?",
        &[text(request), text(TURN_REQUEST)],
    )
    .await?
    .map(|row| row.text("value"))
    .transpose()
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
fn frozen_input<'a>(entries: &'a [Value], turn_key: &Value) -> Option<&'a Value> {
    let mut key = turn_key.clone();
    key.as_array_mut()?.last_mut()?["name"] = json!("$input");
    entries
        .iter()
        .find(|entry| entry["kind"] == "read" && entry["key"] == key)
        .and_then(|entry| entry["payload"].get("value"))
}

fn check_frozen_request<'a>(entries: &'a [Value], params: &Value) -> Result<Option<&'a Value>> {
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
    let completed = earlier_turns.find(|entry| entry["payload"]["status"] == "completed");
    let anchor = completed.map(|entry| {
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
    Ok(completed)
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
        let refuse = |entries: &[Value], params: &Value| {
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

#[cfg(all(test, unix, feature = "cold-retry-spike"))]
#[path = "renderer_admission/cold_tests.rs"]
mod cold_tests;
