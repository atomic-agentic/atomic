// SPDX-License-Identifier: Apache-2.0

//! `atomic gates`: enroll the local operator's credential, list gates and
//! decide them, from any terminal on the machine.
//!
//! Every decision carries the operator's credential from the configured
//! store (see [`atomic_core::credential`]); the gate store checks it.
//! Enrollment is a person's explicit command, run from a terminal.

use crate::shown;
use anyhow::{Context, bail};
use atomic_core::credential;
use atomic_core::state::ProjectState;
use atomic_durable::Durare;
use atomic_durable::gate::{
    self, DecisionCommand, GateFilter, HumanCredential, Principal, Verdict,
};
use clap::{Args, Subcommand};
use std::io::IsTerminal;

#[derive(Debug, Subcommand)]
pub enum GatesCommand {
    /// Enroll your operator credential for this project, from a terminal.
    Enroll {
        /// Replace the credential the gate store knows for you, after
        /// losing it or to rotate it.
        #[arg(long)]
        replace: bool,
    },
    /// List the project's gates, open ones only unless --all.
    List {
        /// Resolved gates too.
        #[arg(long)]
        all: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a gate.
    Approve {
        #[command(flatten)]
        gate: GateArg,
        #[command(flatten)]
        args: DecideArgs,
    },
    /// Reject a gate.
    Reject {
        #[command(flatten)]
        gate: GateArg,
        #[command(flatten)]
        args: DecideArgs,
    },
    /// Answer a question gate.
    Answer {
        /// The gate's id, as `atomic gates list` shows it.
        gate: String,
        /// The answer: JSON, or else the text itself.
        answer: String,
        #[command(flatten)]
        args: DecideArgs,
    },
}

#[derive(Debug, Args)]
pub struct GateArg {
    /// The gate's id, as `atomic gates list` shows it.
    gate: String,
}

#[derive(Debug, Args)]
pub struct DecideArgs {
    /// A comment to record with the decision.
    #[arg(long)]
    comment: Option<String>,
    /// The proposal digest you looked at; defaults to the gate's.
    #[arg(long)]
    proposal: Option<String>,
    /// A command id, to send the same decision again safely; a new one by
    /// default.
    #[arg(long)]
    command_id: Option<String>,
}

/// The local operator: the account running this command.
fn operator() -> (String, Principal) {
    let user = credential::operator_user();
    let principal = Principal::local(&user);
    (user, principal)
}

pub async fn run(command: GatesCommand, state: &ProjectState) -> anyhow::Result<()> {
    // The store the project's runs use: its SQLite database, or PostgreSQL
    // when ATOMIC_DATABASE_URL names one.
    let database = crate::engine::database(state)?;
    let rt = Durare::open(
        &database,
        None,
        atomic_app::pipeline::LAYOUT_VERSION,
        &crate::engine::store_project(state)?,
    )
    .await
    .with_context(|| {
        format!(
            "open the gate store at {}",
            crate::engine::describe(&database)
        )
    })?;
    match command {
        GatesCommand::Enroll { replace } => enroll(&rt, state, replace).await,
        GatesCommand::List { all, json } => list(&rt, all, json).await,
        GatesCommand::Approve { gate, args } => {
            decide(&rt, state, &gate.gate, args, Verdict::Approve, None).await
        }
        GatesCommand::Reject { gate, args } => {
            decide(&rt, state, &gate.gate, args, Verdict::Reject, None).await
        }
        GatesCommand::Answer { gate, answer, args } => {
            decide(&rt, state, &gate, args, Verdict::Approve, Some(answer)).await
        }
    }
}

async fn enroll(rt: &Durare, state: &ProjectState, replace: bool) -> anyhow::Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!("atomic gates enroll is a person's command: run it from a terminal");
    }
    let (user, principal) = operator();
    let store = credential::configured_store(state.root())?;
    let account = credential::operator_account(state, &user);
    let outcome = if replace {
        // The gate store first: if keeping the secret then fails, the old
        // one no longer decides anything, and running this again recovers.
        let secret = credential::fresh_secret()?;
        let outcome =
            gate::replace_enrollment(rt, &HumanCredential::new(principal.clone(), secret.clone()))
                .await?;
        store.save(&account, &secret)?;
        outcome
    } else {
        let (secret, _) = credential::load_or_create(store.as_ref(), &account)?;
        match gate::enroll(rt, &HumanCredential::new(principal.clone(), secret)).await {
            Ok(outcome) => outcome,
            Err(gate::EnrollError::Different(_)) => bail!(
                "the gate store knows another credential for {principal}; if you lost yours, \
                 or want a new one, run atomic gates enroll --replace"
            ),
            Err(e) => return Err(e.into()),
        }
    };
    let said = match outcome {
        gate::Enrollment::Enrolled => "enrolled",
        gate::Enrollment::AlreadyEnrolled => "already enrolled",
        gate::Enrollment::Replaced => "enrolled a new credential for",
    };
    println!("{said} {}", shown::line(principal.as_str()));
    Ok(())
}

/// The project's gates, open ones only unless `all`: what `atomic gates
/// list --json` prints, and the console's API answers.
pub(crate) async fn listed(rt: &Durare, all: bool) -> anyhow::Result<Vec<gate::Gate>> {
    Ok(gate::gates(
        rt,
        GateFilter {
            open_only: !all,
            run: None,
        },
    )
    .await?)
}

async fn list(rt: &Durare, all: bool, json: bool) -> anyhow::Result<()> {
    let gates = listed(rt, all).await?;
    if json {
        // For a program, but often read on a terminal: what a model wrote
        // in a gate is escaped there too, and reads as the same JSON.
        println!("{}", shown::json(&serde_json::to_string_pretty(&gates)?));
        return Ok(());
    }
    // Titles, what gates show and their choices can come from a model: all
    // of it is printed through the sanitizer.
    for g in &gates {
        let state = match &g.resolution {
            None => "open".to_owned(),
            Some(gate::Resolution::Expired { .. }) => "expired".to_owned(),
            Some(gate::Resolution::Defaulted { answer, .. }) => {
                format!("silence selected {}", shown::value(answer))
            }
            Some(gate::Resolution::Decided(d)) => {
                let by = shown::line(d.by.as_str());
                match &d.answer {
                    Some(a) => format!("answered {} by {by}", shown::value(a)),
                    None => format!("{} by {by}", format!("{:?}", d.verdict).to_lowercase()),
                }
            }
        };
        println!(
            "{}  {}  [{state}]",
            shown::line(&g.id),
            shown::line(&g.title)
        );
        if !g.show.is_null() {
            println!("    shows: {}", shown::value(&g.show));
        }
        if let Some(q) = &g.question {
            match q.choices() {
                Some(choices) => {
                    let listed: Vec<String> = choices
                        .iter()
                        .enumerate()
                        .map(|(i, c)| format!("{}) {}", shown::label(i), shown::value(c)))
                        .collect();
                    println!("    choices: {}", listed.join("  "));
                }
                None => println!("    answer: {}", shown::value(&q.answer)),
            }
            if let (Some(default), Some(_)) = (&q.default, g.deadline) {
                println!("    silence selects: {}", shown::value(default));
            }
        }
    }
    Ok(())
}

/// The local operator's account, principal and secret for this project,
/// from the configured store.
fn operator_secret(state: &ProjectState) -> anyhow::Result<(String, Principal, String)> {
    let (user, principal) = operator();
    let store = credential::configured_store(state.root())?;
    let account = credential::operator_account(state, &user);
    let secret = credential::operator_secret(store.as_ref(), &account)?.with_context(|| {
        format!("{principal} has no operator credential here; run atomic gates enroll")
    })?;
    Ok((user, principal, secret))
}

/// The local operator's credential for this project, from the configured
/// store.
pub(crate) fn operator_credential(state: &ProjectState) -> anyhow::Result<HumanCredential> {
    let (_, principal, secret) = operator_secret(state)?;
    Ok(HumanCredential::new(principal, secret))
}

/// Decide `found` as the local operator, with their credential, and wake
/// its run.
#[allow(clippy::too_many_arguments)] // each is one part of the decision
pub(crate) async fn decide_as_operator(
    rt: &Durare,
    state: &ProjectState,
    found: &gate::Gate,
    verdict: Verdict,
    comment: Option<String>,
    answer: Option<serde_json::Value>,
    proposal: Option<String>,
    command_id: Option<String>,
) -> anyhow::Result<gate::Decision> {
    let credential = operator_credential(state)?;
    decide_with_credential(
        rt,
        state,
        &credential,
        found,
        verdict,
        comment,
        answer,
        proposal,
        command_id,
    )
    .await
}

/// [`decide_as_operator`], with the operator's `credential` already read.
#[allow(clippy::too_many_arguments)] // each is one part of the decision
async fn decide_with_credential(
    rt: &Durare,
    state: &ProjectState,
    credential: &HumanCredential,
    found: &gate::Gate,
    verdict: Verdict,
    comment: Option<String>,
    answer: Option<serde_json::Value>,
    proposal: Option<String>,
    command_id: Option<String>,
) -> anyhow::Result<gate::Decision> {
    let command = DecisionCommand {
        command_id: command_id_or_new(command_id)?,
        gate: found.id.clone(),
        verdict,
        comment,
        proposal: proposal.unwrap_or_else(|| found.proposal.clone()),
        answer,
    };
    decide_with(rt, state, credential, found, command).await
}

/// The longest a decision's gate, command id, proposal or comment may be,
/// whoever sends it: `atomic-admin`'s schema says the same.
pub(crate) const MAX_DECISION_TEXT: usize = 4096;

/// The most an answer may take, serialized, whoever sends it:
/// `atomic-admin`'s bound on a call's arguments is the same.
pub(crate) const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// Refused, naming the field and never quoting it, when a part of
/// `command` is longer than a decision takes.
fn within_limits(command: &DecisionCommand) -> anyhow::Result<()> {
    // `scripts/controls/decision-limits.row` switches this off.
    for (field, text) in [
        ("gate", Some(&command.gate)),
        ("command id", Some(&command.command_id)),
        ("proposal", Some(&command.proposal)),
        ("comment", command.comment.as_ref()),
    ] {
        if text.is_some_and(|t| t.chars().count() > MAX_DECISION_TEXT) {
            bail!("the decision's {field} is longer than {MAX_DECISION_TEXT} characters");
        }
    }
    if let Some(answer) = &command.answer
        && serde_json::to_vec(answer)?.len() > MAX_ANSWER_BYTES
    {
        bail!("the decision's answer takes more than {MAX_ANSWER_BYTES} bytes");
    }
    Ok(())
}

/// `command_id`, or a new one.
fn command_id_or_new(command_id: Option<String>) -> anyhow::Result<String> {
    Ok(match command_id {
        Some(id) => id,
        None => format!(
            "cli-{}",
            credential::fresh_secret()?.get(..32).unwrap_or_default()
        ),
    })
}

/// Record `command`, on `found`, as the person `credential` proves, and
/// wake its run: the one decision path of every person's command, the
/// terminal's prompt, `atomic gates` and `atomic-admin` alike.
pub(crate) async fn decide_with(
    rt: &Durare,
    state: &ProjectState,
    credential: &HumanCredential,
    found: &gate::Gate,
    command: DecisionCommand,
) -> anyhow::Result<gate::Decision> {
    within_limits(&command)?;
    let store =
        atomic_core::artifact::LocalStore::for_project(state).context("the artifact store")?;
    let decision = decide_keeping_what_it_names(rt, &store, credential, command).await?;
    // The decision is recorded; waking the run is not part of it. Say so if
    // it fails, rather than leave the run to its deadline unannounced.
    if let Err(e) = gate::redeliver(rt).await {
        atomic_core::redact::Line::new()
            .plain("warning: the decision is recorded, but waking run ")
            .shown(&found.run)
            .plain(" failed: ")
            .redacted(&e.to_string())
            .plain("; atomic serve or atomic runs resume ")
            .shown(&found.run)
            .plain(" delivers it")
            .log();
    }
    // A park released while its run was down is delivered here too.
    if let Err(e) = atomic_durable::release::redeliver(rt).await {
        atomic_core::log_line!("warning: waking runs whose parks were released failed: {e}");
    }
    Ok(decision)
}

/// Record `command` as `credential`, keeping what its answer and comment
/// name from a sweep until it is recorded: a sweep reads the decision from
/// then on (see [`atomic_app::retention::deciding_keeping_named`]).
async fn decide_keeping_what_it_names(
    rt: &Durare,
    store: &atomic_core::artifact::LocalStore,
    credential: &HumanCredential,
    command: DecisionCommand,
) -> anyhow::Result<gate::Decision> {
    let (gate_id, answer, comment) = (
        command.gate.clone(),
        command.answer.clone(),
        command.comment.clone(),
    );
    atomic_app::retention::deciding_keeping_named(
        store,
        &gate_id,
        answer.as_ref(),
        comment.as_deref(),
        || async move { Ok(gate::decide(rt, credential, command).await?) },
    )
    .await
}

async fn decide(
    rt: &Durare,
    state: &ProjectState,
    gate_id: &str,
    args: DecideArgs,
    verdict: Verdict,
    answer: Option<String>,
) -> anyhow::Result<()> {
    // Raw: an error is redacted, then escaped, where it is reported.
    let missing = format!("no gate {gate_id}");
    let missing = format!(
        "{missing} in the project at {}; run this in the gate's project, or name it with \
         --project",
        state.root().display()
    );
    let found = gate::find(rt, gate_id).await?.context(missing)?;
    // Read as the prompt reads it.
    let answer = answer.map(|text| match &found.question {
        Some(q) => shown::answer(q, &text),
        None => serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)),
    });
    // Read once, before anything is sent: a keyring read can ask the person
    // for it, and the decision is made with it here or by atomic-admin.
    let (user, principal, secret) = operator_secret(state)?;
    // One command id whichever process records it, so it acts once.
    let command_id = Some(command_id_or_new(args.command_id)?);
    let decision = match through_admin(
        state,
        (&user, &secret),
        &found,
        verdict,
        &args.comment,
        &answer,
        &args.proposal,
        &command_id,
    )
    .await?
    {
        Some(decision) => decision,
        None => {
            decide_with_credential(
                rt,
                state,
                &HumanCredential::new(principal, secret),
                &found,
                verdict,
                args.comment,
                answer,
                args.proposal,
                command_id,
            )
            .await?
        }
    };
    let what = match &decision.answer {
        Some(a) => format!("answered {}", shown::value(a)),
        None => format!("{:?}", decision.verdict).to_lowercase(),
    };
    println!(
        "{} {what} by {} ({})",
        shown::line(&found.id),
        shown::line(decision.by.as_str()),
        shown::line(&decision.command)
    );
    Ok(())
}

/// Send the decision to `atomic-admin`, when the process running the
/// project serves it, with the operator's credential: the run's own process
/// records it and wakes the run. `None` when nothing serves it here, so
/// the decision is made in this process, on the same path.
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)] // each is one part of the decision
async fn through_admin(
    state: &ProjectState,
    (user, secret): (&str, &str),
    found: &gate::Gate,
    verdict: Verdict,
    comment: &Option<String>,
    answer: &Option<serde_json::Value>,
    proposal: &Option<String>,
    command_id: &Option<String>,
) -> anyhow::Result<Option<gate::Decision>> {
    use atomic_core::admin::{AdminClient, Presented};
    let here = |why: String| {
        atomic_core::redact::Line::new()
            .plain("atomic: ")
            .redacted(&why)
            .plain("; deciding in this process instead")
            .log();
        Ok(None)
    };
    // Nothing is sent yet: whatever fails here, the decision is made in
    // this process, on the same path, with the same credential.
    // `scripts/controls/admin-client-falls-back.row` switches this off.
    let mut client = match AdminClient::connect(&state.private_dir()).await {
        Ok(Some(client)) => client,
        Ok(None) => return Ok(None),
        Err(e) => return here(format!("atomic-admin did not answer: {e}")),
    };
    // The credential goes only to the process that runs the project's
    // work, as its execution lock names it. The owner file names a pid only
    // while the lock is held: a holder that died leaves its pid there, for
    // whatever process has it next.
    let held = match state.execution_lock_is_held() {
        Ok(held) => held,
        Err(e) => {
            return here(format!(
                "cannot tell whether the project's execution lock is held: {e}"
            ));
        }
    };
    // `scripts/controls/admin-client-lock-held.row` switches this off.
    if !held {
        return here(
            "nothing holds the project's execution lock, so what answers atomic-admin's socket \
             is not running the project's work"
                .into(),
        );
    }
    let holder = state.lock_holder().map(|h| h.pid);
    // `scripts/controls/admin-client-checks-peer.row` switches this off.
    let answering = client.peer_pid().and_then(|p| u32::try_from(p).ok());
    let ours = holder.is_some() && answering == holder;
    if !ours {
        return here(format!(
            "the process answering at atomic-admin's socket ({}) is not the one running the \
             project's work ({})",
            client
                .peer_pid()
                .map_or_else(|| "unknown".into(), |p| format!("pid {p}")),
            holder.map_or_else(|| "none".into(), |p| format!("pid {p}"))
        ));
    }
    let mut arguments = serde_json::json!({
        "gate": found.id,
        "command_id": command_id_or_new(command_id.clone())?,
        "proposal": proposal.clone().unwrap_or_else(|| found.proposal.clone()),
    });
    if let Some(comment) = comment {
        arguments["comment"] = comment.clone().into();
    }
    if let Some(answer) = answer {
        arguments["answer"] = answer.clone();
    }
    let tool = match verdict {
        Verdict::Approve => "gate_approve",
        Verdict::Reject => "gate_reject",
    };
    let sent = client
        .call(tool, arguments.clone(), Some(&Presented::new(user, secret)))
        .await
        .with_context(|| {
            format!(
                "send the decision to atomic-admin (command {}; if it was sent, sending it \
                 again with --command-id acts once)",
                arguments["command_id"].as_str().unwrap_or_default()
            )
        })?;
    admin_answered(sent, arguments["command_id"].as_str().unwrap_or_default())
}

/// What atomic-admin's answer to the decision sent as `command_id` means
/// here: the decision it recorded; `None` when it is stopping and did
/// nothing, so the decision is made in this process, under the same command
/// id; or the refusal. A decision it may or may not have recorded before it
/// stopped is a refusal that says to read the gate before deciding again,
/// and names the command id to send it again with, never decided here.
#[cfg(target_os = "linux")]
fn admin_answered(
    sent: atomic_core::admin::Reply,
    command_id: &str,
) -> anyhow::Result<Option<gate::Decision>> {
    use atomic_core::admin::{Reply, STOPPED, STOPPED_MID_CALL};
    match sent {
        Reply::Done(done) => Ok(Some(
            serde_json::from_value(done["decided"].clone())
                .context("atomic-admin's answer names no decision")?,
        )),
        // `scripts/controls/gates-stopped-decides-here.row` switches this off.
        Reply::Refused { message, .. } if message == STOPPED => {
            atomic_core::log_line!(
                "atomic: atomic-admin is stopping and did nothing; deciding in this process \
                 instead"
            );
            Ok(None)
        }
        // It says to read the gate before deciding again.
        // `scripts/controls/gates-mid-call-names-command.row` switches this off.
        Reply::Refused { message, .. } if message == STOPPED_MID_CALL => Err(anyhow::anyhow!(
            "{message} (command {command_id}; sending it again with --command-id \
             {command_id} acts once)"
        )),
        Reply::Refused { message, .. } => Err(anyhow::anyhow!(message)),
    }
}

/// No `atomic-admin` is served off Linux.
#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
async fn through_admin(
    _state: &ProjectState,
    _credential: (&str, &str),
    _found: &gate::Gate,
    _verdict: Verdict,
    _comment: &Option<String>,
    _answer: &Option<serde_json::Value>,
    _proposal: &Option<String>,
    _command_id: &Option<String>,
) -> anyhow::Result<Option<gate::Decision>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// atomic-admin's answer to a decision: the decision it recorded is the
    /// one; when it is stopping and did nothing, the decision is made here
    /// instead; when it stopped part way through, the person is told to
    /// read the gate first, and nothing is decided here; any other refusal
    /// is said as it is.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_decision_is_made_here_only_when_atomic_admin_did_nothing() {
        use atomic_core::admin::{Reply, STOPPED, STOPPED_MID_CALL};
        let id = "cli-7";
        assert!(
            admin_answered(Reply::refused(STOPPED), id)
                .expect("decided here")
                .is_none()
        );
        let mid = admin_answered(Reply::refused(STOPPED_MID_CALL), id).expect_err("refused");
        assert_eq!(
            mid.to_string(),
            format!(
                "{STOPPED_MID_CALL} (command cli-7; sending it again with --command-id cli-7 \
                 acts once)"
            )
        );
        assert!(mid.to_string().contains("before deciding again"), "{mid}");
        let other = admin_answered(Reply::refused("the gate is decided"), id).expect_err("refused");
        assert_eq!(other.to_string(), "the gate is decided");
        let none = admin_answered(Reply::Done(serde_json::json!({})), id)
            .expect_err("an answer that names no decision");
        assert!(none.to_string().contains("names no decision"), "{none}");
    }
    use atomic_core::artifact::{ArtifactStore, Grace, LocalStore, Provenance};
    use atomic_durable::gate::{Deployment, GateSpec, OnTimeout, Question, Tier};
    use atomic_durable::{DurableRuntime, DurareContext};
    use std::collections::BTreeSet;
    use std::time::Duration;

    /// The deciding commands keep what an answer and a comment name from a
    /// sweep that read the gate store before the decision: here the sweep
    /// reads the gate open, the operator answers and comments naming content
    /// stored long ago, and
    /// the sweep's delete, with a grace that covers what was just written,
    /// keeps it.
    #[test]
    fn an_answer_the_deciding_commands_record_is_kept_from_a_sweep_already_reading() {
        atomic_core::testing::on_codex_runtime(async {
            let dir = std::env::temp_dir()
                .join(format!("atomic-gates-answer-kept-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch");
            let store = LocalStore::open(dir.join("artifacts")).expect("artifacts");
            let put = |bytes: &'static [u8]| {
                store
                    .put(&mut &bytes[..], Provenance::default())
                    .expect("put")
                    .artifact
            };
            let (chosen, noted, loose) = (
                put(b"the file chosen long ago"),
                put(b"the file a comment names"),
                put(b"nothing names this"),
            );
            for blob in store.stored().expect("stored") {
                let path = dir
                    .join("artifacts/blobs/sha256")
                    .join(&blob.digest()[..2])
                    .join(&blob.digest()[2..]);
                std::fs::File::open(&path)
                    .and_then(|f| {
                        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
                    })
                    .expect("backdate");
            }
            let mut rt = Durare::sqlite(&dir.join("atomic.db")).await.expect("store");
            rt.register("asking", |ctx: DurareContext, (): ()| async move {
                let spec = GateSpec {
                    workflow: "asking".into(),
                    title: "Which file?".into(),
                    show: serde_json::json!({}),
                    evidence: Vec::new(),
                    approvers: gate::resolve(
                        "accept",
                        None,
                        &Deployment::Local {
                            operator: Principal::local("dev"),
                        },
                    )
                    .map_err(|e| atomic_durable::DurableError::Failed(e.to_string()))?,
                    tier: Tier::High,
                    timeout: None,
                    on_timeout: OnTimeout::Reject,
                    question: Some(Question {
                        answer: serde_json::json!({"type": "object"}),
                        remember: false,
                        default: None,
                    }),
                };
                gate::gate(&ctx, "accept", spec).await
            });
            rt.launch().await.expect("launch");
            rt.start("asking", "asking-run", ()).await.expect("start");
            let id = gate::gate_id("asking-run", "accept");
            let found = loop {
                if let Some(g) = gate::find(&rt, &id).await.expect("find") {
                    break g;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            let me = HumanCredential::new(Principal::local("dev"), "the operator's secret");
            gate::enroll(&rt, &me).await.expect("enroll");

            let kept = atomic_app::retention::read_kept(&store, &rt, &BTreeSet::new())
                .await
                .expect("read");
            assert!(!kept.artifacts.contains(&chosen));
            let answer = serde_json::json!({"file": format!("sha256:{}", chosen.digest())});
            decide_keeping_what_it_names(
                &rt,
                &store,
                &me,
                DecisionCommand {
                    command_id: "kept".into(),
                    gate: found.id.clone(),
                    verdict: Verdict::Approve,
                    comment: Some(format!("as in sha256:{}", noted.digest())),
                    proposal: found.proposal.clone(),
                    answer: Some(answer),
                },
            )
            .await
            .expect("decided");
            let swept = store
                .sweep(
                    &kept.artifacts,
                    Grace::at_least(Duration::from_secs(60)),
                    kept.read_at,
                )
                .expect("sweep");
            assert_eq!(swept.removed, [loose]);
            let stored = store.stored().expect("stored");
            assert!(stored.contains(&chosen), "the answer's content was swept");
            assert!(stored.contains(&noted), "the comment's content was swept");
            rt.shutdown(Duration::from_secs(5)).await.expect("shutdown");
            let _ = std::fs::remove_dir_all(&dir);
        });
    }
}
