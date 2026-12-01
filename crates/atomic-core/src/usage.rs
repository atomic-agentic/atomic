// SPDX-License-Identifier: Apache-2.0

//! Metering model calls, and an exec atom's command.
//!
//! Every model call an atom makes, the first turn and any repair turn alike,
//! and every exec atom's command (a [`Call`] that is [`Call::work`]), passes
//! through a [`Meter`]: [`Meter::admit`] before the call is
//! dispatched, and [`Meter::settle`] once, after it, with what the provider
//! reported. A meter that refuses admission stops the atom before the call
//! goes out, with [`Exhausted`]; the atom's run fails with
//! [`crate::AtomError::Budget`], which a durable workflow turns into a parked
//! run.
//!
//! The meter itself is the caller's: a durable workflow gives each atom step a
//! meter backed by its usage ledger, which reserves the call's whole bound
//! before dispatch and settles it by a stable request and attempt id. A run
//! with no meter ([`Metering::none`]) is not accounted, which suits tests and
//! one-off diagnostics only.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tokens one model call used, as the provider reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    /// Input tokens, including any cached input.
    pub input_tokens: i64,
    /// Output tokens, including reasoning.
    pub output_tokens: i64,
}

impl Usage {
    /// Input and output together.
    pub fn total(&self) -> i64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// The call about to be dispatched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// Its position among the atom run's calls, from 0: the first turn is 0,
    /// a repair turn 1. Stable across a re-run of the same step.
    pub index: u32,
    /// The model it goes to.
    pub model: String,
    /// An upper bound on its input tokens, when the caller can tell: the
    /// size of the request in bytes, since no token is shorter than a byte.
    /// The meter records it in the call's declared maximum.
    pub input_bound: Option<u64>,
    /// Whether it is a whole agent turn, such as a Codex turn, that may make
    /// several provider requests and run tools between them: it reserves
    /// the atom's remaining active time, not one request's.
    pub turn: bool,
    /// Whether it is not a model call but other active work, such as an exec
    /// atom's command: it uses no tokens and costs nothing, and, like a
    /// turn, reserves the active time left and is cut off when it runs out.
    pub work: bool,
    /// For a turn or work, the longest it can take when it has a limit of
    /// its own, such as a command's: it reserves no more of the time left
    /// than that.
    pub longest: Option<Duration>,
}

/// The model name active work that is not a model call is accounted under.
pub const WORK_MODEL: &str = "(command)";

/// What an admitted call may use: the runtime holds the call to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limit {
    /// The output tokens it may return, sent to the provider as the call's
    /// output limit.
    pub output_tokens: Option<u64>,
    /// How long it may take: it is cut off after this.
    pub time: Option<Duration>,
}

impl Limit {
    /// `default`, or this limit's time if it is shorter.
    pub fn time_within(&self, default: Duration) -> Duration {
        self.time.map_or(default, |t| t.min(default))
    }
}

/// A call the meter admitted, to be settled once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    /// The meter's id for the request.
    pub request: String,
    /// Which attempt at the request this is, from 1.
    pub attempt: i64,
    /// The model the call goes to.
    pub model: String,
    /// When it was admitted, for the active time it took.
    pub admitted: Instant,
    /// What the call may use: its reservation.
    pub limit: Limit,
    /// For a turn, the allowance whose time left set its time limit, such
    /// as `atom:<run>:<step>`.
    pub bounded_by: Option<String>,
    /// What the meter does if the ticket is dropped unsettled, as when the
    /// task that holds it panics or is cancelled.
    pub release: Release,
}

/// What a meter does for a ticket dropped unsettled, such as stopping its
/// call's heartbeat: run once, when the last clone of the ticket is dropped.
/// Settling the ticket drops it too, so the meter's settlement does the
/// same first, and running it again then changes nothing.
#[derive(Clone, Default)]
pub struct Release(Option<Arc<OnDrop>>);

/// The action a [`Release`] runs when its last clone is dropped.
struct OnDrop(std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        let release = match self.0.get_mut() {
            Ok(release) => release.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(release) = release {
            release();
        }
    }
}

impl Release {
    /// Run `release` when the ticket is dropped.
    pub fn new(release: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Arc::new(OnDrop(std::sync::Mutex::new(Some(
            Box::new(release),
        ))))))
    }
}

/// Every release is alike to a ticket's equality: what it runs is not part
/// of the call.
impl PartialEq for Release {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Release {}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Release(..)"
        } else {
            "Release(none)"
        })
    }
}

/// An admission: the ticket to settle, if the call is metered, and the
/// limit to hold it to.
pub type Admitted = (Option<Ticket>, Limit);

/// How a call ended, for its settlement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The provider answered and reported this usage. A failed or rejected
    /// answer still spent it.
    Reported(Usage),
    /// The call may have reached the provider, but no usage is known: it
    /// stays charged at its bound: atomic has no lookup of one call's usage,
    /// and OpenAI, Azure OpenAI and local servers, as atomic calls them,
    /// offer none.
    Unknown,
    /// Part of what the call spent is known: it reported `reported`, and
    /// was then stopped with a provider request in flight, which reported
    /// nothing. The request in flight is taken to be as large as one
    /// request's bound, or as `last`, the last request that reported, if
    /// that was larger: a turn's requests grow as it goes. It is charged the
    /// reported usage and that estimate, at least its reservation, and the
    /// charge keeps that value, as an unknown one does.
    Partial {
        /// What it reported.
        reported: Usage,
        /// What its last request that reported used, if any did.
        last: Option<Usage>,
    },
    /// The call certainly never reached the provider, so nothing was spent.
    NotDispatched,
}

/// Admission was refused: a cap leaves no room for the call's bound.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct Exhausted {
    /// Why, for a person.
    pub reason: String,
    /// The allowance with no room, when the ledger named one.
    pub scope: Option<String>,
}

/// Why the meter could not admit or settle a call.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MeterError {
    /// A cap leaves no room: the run parks.
    #[error(transparent)]
    Exhausted(#[from] Exhausted),
    /// The meter's store failed. The call is not dispatched; an admitted one
    /// stays charged at its bound.
    #[error("the usage ledger: {0}")]
    Store(String),
    /// The meter cannot account for the call as its budget requires, such
    /// as a call to a model with no price under a dollar cap. The call is
    /// not dispatched, and the atom fails.
    #[error("{0}")]
    Unaccountable(String),
}

/// A boxed future, for the object-safe [`Meter`].
pub type MeterFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, MeterError>> + Send + 'a>>;

/// Revalidate an admitted turn in the retained server immediately before handling it.
#[cfg(all(unix, feature = "cold-retry-spike"))]
pub type TurnDispatchGrant = Box<dyn FnOnce() -> MeterFuture<'static, ()> + Send>;

/// What admits and settles an atom's model calls.
pub trait Meter: Send + Sync {
    /// Reserve `call`'s bound before it is dispatched, or refuse it.
    fn admit(&self, call: Call) -> MeterFuture<'_, Ticket>;

    /// Authorize the hosted turn's exact thread and client message immediately before sending.
    /// A retry here follows a transport result proving that its earlier call was never sent.
    fn before_turn_dispatch<'a>(
        &'a self,
        ticket: &'a Ticket,
        thread_id: &'a str,
        input_id: &'a str,
        known_unsent_retry: bool,
    ) -> MeterFuture<'a, ()> {
        let _ = (ticket, thread_id, input_id, known_unsent_retry);
        Box::pin(async { Ok(()) })
    }

    /// Bind a single-use server check to the turn whose dispatch was marked durable.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn turn_dispatch_grant(
        &self,
        ticket: &Ticket,
        thread_id: &str,
        input_id: &str,
    ) -> Result<Option<TurnDispatchGrant>, MeterError> {
        let _ = (ticket, thread_id, input_id);
        Ok(None)
    }

    /// Check the durable authority to use an exact completed checkpoint as a fork source.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn before_recorded_fork<'a>(
        &'a self,
        thread_id: &'a str,
        turn_id: &'a str,
        input_id: &'a str,
    ) -> MeterFuture<'a, ()> {
        let _ = (thread_id, turn_id, input_id);
        Box::pin(async {
            Err(MeterError::Unaccountable(
                "the recorded Codex fork has no graph authority".into(),
            ))
        })
    }

    /// Settle `ticket` with how its call ended. Settling a ticket again
    /// changes nothing.
    fn settle(&self, ticket: Ticket, outcome: Outcome) -> MeterFuture<'_, ()>;

    /// Record what the call of `ticket`, still running, has reported so far,
    /// as an [`Outcome::Partial`]: so that a call whose process stops or dies
    /// before it is settled stays charged at least that, and the request it
    /// may have in flight. Recording it again with more replaces it; the
    /// call's settlement replaces it in turn. A meter that keeps nothing
    /// between admission and settlement records nothing.
    fn progress<'a>(&'a self, ticket: &'a Ticket, outcome: Outcome) -> MeterFuture<'a, ()> {
        let _ = (ticket, outcome);
        Box::pin(async { Ok(()) })
    }
}

/// The meter a runtime's calls go through, if any.
#[derive(Clone, Default)]
pub struct Metering(Option<Arc<dyn Meter>>);

impl Metering {
    /// No meter: calls are not accounted.
    pub fn none() -> Self {
        Self(None)
    }

    /// Calls go through `meter`.
    pub fn new(meter: Arc<dyn Meter>) -> Self {
        Self(Some(meter))
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(crate) fn into_fixture_meter(self) -> Arc<dyn Meter> {
        self.0
            .expect("a retained turn fixture requires a real meter")
    }

    /// Whether calls are accounted.
    pub fn is_metered(&self) -> bool {
        self.0.is_some()
    }

    /// Admit `call`; with no meter, no ticket and no limit.
    pub async fn admit(&self, call: Call) -> Result<Admitted, MeterError> {
        match &self.0 {
            Some(meter) => meter.admit(call).await.map(|t| {
                let limit = t.limit;
                (Some(t), limit)
            }),
            None => Ok((None, Limit::default())),
        }
    }

    /// Ask the meter to authorize a hosted Codex send under its admitted ticket.
    pub(crate) async fn before_turn_dispatch(
        &self,
        ticket: Option<&Ticket>,
        thread_id: &str,
        input_id: &str,
        known_unsent_retry: bool,
    ) -> Result<(), MeterError> {
        match (&self.0, ticket) {
            (Some(meter), Some(ticket)) => {
                meter
                    .before_turn_dispatch(ticket, thread_id, input_id, known_unsent_retry)
                    .await
            }
            (None, None) => Ok(()),
            _ => Err(MeterError::Unaccountable(
                "hosted Codex turn has no matching usage ticket".into(),
            )),
        }
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(crate) fn turn_dispatch_grant(
        &self,
        ticket: Option<&Ticket>,
        thread_id: &str,
        input_id: &str,
    ) -> Result<Option<TurnDispatchGrant>, MeterError> {
        match (&self.0, ticket) {
            (Some(meter), Some(ticket)) => meter.turn_dispatch_grant(ticket, thread_id, input_id),
            _ => Ok(None),
        }
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(crate) async fn before_recorded_fork(
        &self,
        thread_id: &str,
        turn_id: &str,
        input_id: &str,
    ) -> Result<(), MeterError> {
        self.0
            .as_ref()
            .ok_or_else(|| {
                MeterError::Unaccountable("the recorded Codex fork has no meter".into())
            })?
            .before_recorded_fork(thread_id, turn_id, input_id)
            .await
    }

    /// Record what the call of `ticket` has reported so far, if it is
    /// metered (see [`Meter::progress`]).
    pub async fn progress(
        &self,
        ticket: Option<&Ticket>,
        outcome: Outcome,
    ) -> Result<(), MeterError> {
        match (&self.0, ticket) {
            (Some(meter), Some(ticket)) => meter.progress(ticket, outcome).await,
            _ => Ok(()),
        }
    }

    /// Settle `ticket`, if there is one.
    pub async fn settle(&self, ticket: Option<Ticket>, outcome: Outcome) -> Result<(), MeterError> {
        match (&self.0, ticket) {
            (Some(meter), Some(ticket)) => meter.settle(ticket, outcome).await,
            _ => Ok(()),
        }
    }
}

impl std::fmt::Debug for Metering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Metering(metered)"
        } else {
            "Metering(none)"
        })
    }
}

/// An error that stops a conversation because the meter refused or failed,
/// so the caller can tell it from a provider failure.
pub(crate) fn meter_error(e: MeterError) -> anyhow::Error {
    anyhow::Error::new(e)
}

/// The meter's refusal or failure inside `e`, if that is what stopped it.
pub(crate) fn meter_failure(e: &anyhow::Error) -> Option<&MeterError> {
    e.chain().find_map(|c| c.downcast_ref::<MeterError>())
}

/// The run and step a model call is made for, which its span names, and where
/// a call that failed says so. Set by the workflow code that runs a step,
/// around the step's work; see [`for_step`].
#[derive(Clone, Debug)]
pub struct Caller {
    /// The run's workflow ID.
    pub run: String,
    /// The step's ID.
    pub step: String,
    /// What this step's spans say of a call of its own that failed, and what
    /// its run's say once the step failed (see [`Why`]).
    pub why: Why,
}

tokio::task_local! {
    static CALLER: Caller;
}

/// Run `work` as step `step` of run `run`: model calls it makes name them on
/// their spans, and one that fails notes on `why` what its own span says, for
/// this step's span and its run's to say in turn. Give each step a handle of
/// its own (see [`Why::for_step`]), and hand it to the run only when the step
/// itself failed (see [`Why::note_step`]).
pub async fn for_step<F: std::future::Future>(
    run: impl Into<String>,
    step: impl Into<String>,
    why: Why,
    work: F,
) -> F::Output {
    let caller = Caller {
        run: run.into(),
        step: step.into(),
        why,
    };
    CALLER.scope(caller, work).await
}

/// The caller the current task runs for, to carry into a task it spawns.
pub(crate) fn caller() -> Option<Caller> {
    CALLER.try_with(Caller::clone).ok()
}

/// Run `work` for `caller`, as the task that spawned it was.
pub(crate) async fn with_caller<F: std::future::Future>(
    caller: Option<Caller>,
    work: F,
) -> F::Output {
    match caller {
        Some(caller) => CALLER.scope(caller, work).await,
        None => work.await,
    }
}

/// Note on the step the current task runs that one of its model calls failed,
/// as that call's own span says it (see [`Why`]): the step's span and its
/// run's cannot hear the call's error. A call made outside a step notes
/// nothing, since no span outlives it to repeat this.
pub(crate) fn note_step_failure(error: &anyhow::Error) {
    if let Some(caller) = caller() {
        caller.why.note_call(error);
    }
}

/// The span of one model call, named as the GenAI conventions name a chat
/// call, a child of the step's span. Its usage is recorded on it when the
/// provider reports any. A Codex atom's call is one turn, which may make
/// several requests to the provider: its span covers them all.
pub(crate) fn call_span(model: &str, provider: &str) -> tracing::Span {
    let caller = caller();
    let span = tracing::info_span!(
        "chat",
        otel.name = %format!("chat {model}"),
        otel.kind = "client",
        otel.status_code = tracing::field::Empty,
        error.type = tracing::field::Empty,
        gen_ai.operation.name = "chat",
        gen_ai.provider.name = %provider,
        gen_ai.request.model = %model,
        gen_ai.usage.input_tokens = tracing::field::Empty,
        gen_ai.usage.output_tokens = tracing::field::Empty,
        error.message = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
        atomic.workflow.id = tracing::field::Empty,
        atomic.step = tracing::field::Empty,
        atomic.stopped = tracing::field::Empty,
    );
    if let Some(caller) = caller {
        span.record("atomic.workflow.id", caller.run.as_str());
        span.record("atomic.step", caller.step.as_str());
    }
    span
}

/// The provider a base URL names, for `gen_ai.provider.name`: OpenAI's own
/// API, or another that speaks its protocol.
pub(crate) fn provider_name(base_url: &str) -> &'static str {
    if crate::lite::is_openai_api(base_url) {
        "openai"
    } else {
        "openai_compatible"
    }
}

/// Record on `span` what a call spent.
pub(crate) fn record_usage(span: &tracing::Span, usage: &Usage) {
    span.record("gen_ai.usage.input_tokens", usage.input_tokens);
    span.record("gen_ai.usage.output_tokens", usage.output_tokens);
}

/// The most characters of a failed call's error a span carries, with the
/// `…` that ends one that was cut. The run's stored error keeps the whole.
pub const MAX_SPAN_ERROR: usize = 200;

/// What a call's span says of why it failed, redacted and at most
/// [`MAX_SPAN_ERROR`] characters: for an error a provider answered with,
/// its status and the type of error it names, with its HTTP status code;
/// else what failed and its innermost cause, such as a connection's
/// `Connection refused`, rather than every context between, which can
/// repeat the URL.
pub(crate) fn span_error(error: &anyhow::Error) -> (String, Option<u16>) {
    let bounded = |text: &str| crate::redact::bounded(text, MAX_SPAN_ERROR - 1);
    match error
        .chain()
        .find_map(|e| e.downcast_ref::<crate::lite::ProviderError>())
    {
        Some(provider) => (bounded(&provider.summary()), Some(provider.code)),
        None if error.chain().count() > 1 => {
            (bounded(&format!("{error}: {}", error.root_cause())), None)
        }
        None => (bounded(&error.to_string()), None),
    }
}

/// What a span may say about why the thing it covers failed, kept between the
/// model call that knows and the spans that outlive it.
///
/// A durable step's failure travels as text: the engine records the text and
/// hands workflow code new text of its own, so what a step's failure was
/// *caused* by — a provider's answer, with its status and the type of error it
/// named — cannot reach the step's own span, still less its run's, which only
/// ever sees the run's error. So a call that failed notes here what its own
/// span says; the step's span says that, and when the step fails the run takes
/// the note and says the same. The whole failure is never noted: it stays in
/// the run's stored error, where a person reads it.
///
/// A handle says for one thing: [`Why::for_step`] gives a step one, which
/// reaches its model calls as the run and step do (see [`for_step`]), and the
/// run's own is what its workflow passes to its spans. A note lives in this
/// process only: a run resumed after a restart has nothing noted, and its
/// spans say what the failure it recorded says, cut short.
#[derive(Clone, Debug, Default)]
pub struct Why(Arc<Mutex<Option<String>>>);

impl Why {
    /// A note of one step's own, for [`for_step`] and [`Why::note_step`].
    pub fn for_step() -> Self {
        Self::default()
    }

    /// Note that a call this covers failed with `error`, as a span may say it
    /// (see [`span_error`]). The first note is the one kept: it came from the
    /// call that failed first, which is what failed the step.
    pub fn note_call(&self, error: &anyhow::Error) {
        let (message, _) = span_error(error);
        self.note(message);
    }

    /// Note on this what one of its steps noted on a handle of its own, so
    /// that the run's span says what that step's said. Call it when that step
    /// itself failed; a step that succeeded or parked is left to say nothing.
    pub fn note_step(&self, step: &Why) {
        if let Some(message) = step.noted() {
            self.note(message);
        }
    }

    /// Keep the first message noted, and no other. A note is never worth
    /// stopping over: a poisoned lock loses it, and the spans then say what
    /// the run's own error says, cut short.
    fn note(&self, message: String) {
        if let Ok(mut why) = self.0.lock()
            && why.is_none()
        {
            *why = Some(message);
        }
    }

    /// What was noted, or `None` when nothing here failed near a call or a
    /// step.
    pub fn noted(&self) -> Option<String> {
        self.0.lock().ok().and_then(|why| why.clone())
    }
}

/// Record on `span` why a call failed (see [`span_error`]). A call that fails
/// inside a step notes the same text for the step's span and its run's, which
/// cannot hear this error; the call's site does that, as both runtimes do (see
/// [`Why`]).
pub(crate) fn record_error(span: &tracing::Span, error: &anyhow::Error) {
    span.record("otel.status_code", "ERROR");
    span.record(
        "error.type",
        if meter_failure(error).is_some() {
            "atomic.meter"
        } else {
            "atomic.model_call"
        },
    );
    let (message, status) = span_error(error);
    span.record("error.message", message.as_str());
    if let Some(status) = status {
        span.record("http.response.status_code", i64::from(status));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call's time is its own limit, or its default when that is shorter
    /// or it has none.
    #[test]
    fn a_limits_time_is_the_shorter_of_its_own_and_the_default() {
        let five = Duration::from_secs(300);
        let limit = |time: Option<Duration>| Limit {
            output_tokens: None,
            time,
        };
        assert_eq!(limit(None).time_within(five), five);
        assert_eq!(
            limit(Some(Duration::from_millis(700))).time_within(five),
            Duration::from_millis(700)
        );
        assert_eq!(
            limit(Some(Duration::from_secs(3600))).time_within(five),
            five
        );
    }
}
