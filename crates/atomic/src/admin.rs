// SPDX-License-Identifier: Apache-2.0

//! `atomic-admin`'s host: the human-only actions it carries out, for the
//! process that holds the project's execution lock.
//!
//! The server itself, its socket and its MCP are
//! [`atomic_core::admin`]'s. Here each call's credential is checked against
//! the verifier the operator enrolled, before anything is read or done, and
//! a decision goes through the one decision path every person's command
//! takes ([`crate::gates::decide_with`]): the same idempotent command, by
//! the command id the client gives, so a call sent again acts once.

use crate::gates;
use atomic_core::admin::{AdminHost, AdminServer, Presented, Reply};
use atomic_core::state::ProjectState;
use atomic_durable::Database;
use atomic_durable::Durare;
use atomic_durable::gate::{
    self, DecideError, DecisionCommand, HumanCredential, Principal, Verdict,
};
use serde_json::{Value, json};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// The project's gate store, as `atomic-admin` acts on it.
struct GateAdmin {
    rt: Durare,
    state: ProjectState,
}

/// A decision's arguments, as the tools' schemas give them.
#[derive(serde::Deserialize)]
struct Decide {
    gate: String,
    command_id: String,
    proposal: Option<String>,
    comment: Option<String>,
    answer: Option<Value>,
}

impl AdminHost for GateAdmin {
    fn call<'a>(
        &'a self,
        tool: &'a str,
        arguments: Value,
        credential: Presented,
    ) -> Pin<Box<dyn Future<Output = Reply> + Send + 'a>> {
        Box::pin(async move {
            match self.act(tool, arguments, credential).await {
                Ok(reply) => reply,
                Err(e) => Reply::refused(atomic_core::redact::text(&format!("{e:#}")).into_owned()),
            }
        })
    }
}

/// Why a call whose credential is not the one `user` enrolled, or whose
/// `user` enrolled none, is refused: one answer for both.
pub(crate) fn refused_credential(user: &str) -> String {
    format!("atomic-admin refuses the credential presented for local:{user}")
}

/// The server this process serves, until [`stop`].
static SERVED: std::sync::Mutex<Option<AdminServer>> = std::sync::Mutex::new(None);

/// [`stop`], unless a signal comes first: then [`stop_now`]. For a command
/// that ends on its own, where nothing else is listening for one.
pub(crate) async fn stop_unless_signalled() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        stop_now();
        return;
    };
    tokio::select! {
        () = stop() => {}
        _ = interrupt.recv() => stop_now(),
        _ = terminate.recv() => stop_now(),
    }
}

/// Stop the server this process serves at once, removing its socket: a call
/// in flight goes unanswered. For a process told to stop now.
pub(crate) fn stop_now() {
    let served = SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    drop(served);
}

/// Stop the server this process serves, removing its socket: as the process
/// exits, however it exits. Every call a client sends is answered first,
/// within [`atomic_core::admin::AdminServer::stop`]'s bound.
pub(crate) async fn stop() {
    let served = SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(served) = served {
        served.stop().await;
    }
}

impl GateAdmin {
    async fn act(
        &self,
        tool: &str,
        arguments: Value,
        presented: Presented,
    ) -> anyhow::Result<Reply> {
        let credential =
            HumanCredential::new(Principal::local(presented.user()), presented.secret());
        // Before anything is read: a caller without the credential learns
        // nothing, not even whether a gate exists, nor whether the account
        // it names has a credential at all.
        match gate::authenticate(&self.rt, &credential).await {
            Ok(()) => {}
            // `scripts/controls/admin-refusal-uniform.row` switches this off.
            Err(DecideError::NotEnrolled(_) | DecideError::BadCredential(_)) => {
                return Ok(Reply::refused(refused_credential(presented.user())));
            }
            Err(e) => {
                return Ok(Reply::refused(format!(
                    "atomic-admin could not check the credential: {}",
                    atomic_core::redact::text(&e.to_string())
                )));
            }
        }
        let verdict = match tool {
            "gates_list" => {
                let all = arguments
                    .get("all")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let gates = gates::listed(&self.rt, all).await?;
                return Ok(Reply::Done(json!({ "gates": gates })));
            }
            "gate_approve" => Verdict::Approve,
            "gate_reject" => Verdict::Reject,
            other => {
                return Ok(Reply::refused(format!(
                    "`{other}` is not an atomic-admin tool"
                )));
            }
        };
        let decide: Decide = serde_json::from_value(arguments)?;
        let Some(found) = gate::find(&self.rt, &decide.gate).await? else {
            return Ok(Reply::refused(
                DecideError::NoSuchGate(decide.gate).to_string(),
            ));
        };
        let command = DecisionCommand {
            command_id: decide.command_id,
            gate: found.id.clone(),
            verdict,
            comment: decide.comment,
            proposal: decide.proposal.unwrap_or_else(|| found.proposal.clone()),
            answer: decide.answer,
        };
        match gates::decide_with(&self.rt, &self.state, &credential, &found, command).await {
            Ok(decision) => {
                atomic_core::redact::Line::new()
                    .plain("atomic-admin: gate ")
                    .shown(&found.id)
                    .plain(": ")
                    .shown(&format!("{:?}", decision.verdict).to_lowercase())
                    .plain(" by ")
                    .shown(decision.by.as_str())
                    .plain(" (")
                    .shown(&decision.command)
                    .plain(")")
                    .log();
                Ok(Reply::Done(json!({ "decided": decision })))
            }
            Err(e) => match e.downcast_ref::<DecideError>() {
                Some(conflict @ DecideError::Conflict { winning, .. }) => Ok(Reply::Refused {
                    message: conflict.to_string(),
                    detail: Some(json!({ "conflict": { "gate": found.id, "winning": winning } })),
                }),
                Some(refused) => Ok(Reply::refused(refused.to_string())),
                None => Err(e),
            },
        }
    }
}

/// Serve `atomic-admin` for the project whose store is `database`, on a
/// socket in its private directory, until [`stop`]. A server that cannot
/// start is said and left off: gates are still decided with `atomic gates`
/// from a terminal, and nothing is allowed that would not be.
pub(crate) async fn start(state: &ProjectState, database: &Database, project: &str) {
    let started = async {
        let rt = Durare::open(
            database,
            None,
            atomic_app::pipeline::LAYOUT_VERSION,
            project,
        )
        .await?;
        let host = Arc::new(GateAdmin {
            rt,
            state: state.clone(),
        });
        // `scripts/controls/admin-socket-placement.row` switches this off.
        let private = state.private_dir();
        anyhow::Ok(atomic_core::admin::serve(&private, host)?)
    };
    match started.await {
        Ok(server) => {
            *SERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(server);
        }
        Err(e) => {
            atomic_core::redact::Line::new()
                .plain("atomic: warning: atomic-admin is not served: ")
                .redacted(&format!("{e:#}"))
                .plain("; decide gates with `atomic gates` from a terminal")
                .log();
        }
    }
}
