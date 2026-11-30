// SPDX-License-Identifier: Apache-2.0

//! Import and export the project's work graph through the public CLI.

use anyhow::{Context, bail};
use atomic_app::pipeline::{GRAPH_LANE, GRAPH_PIPELINE, GraphPipelineRun, LAYOUT_VERSION, Step};
use atomic_core::git::Git;
use atomic_core::state::ProjectState;
use atomic_core::workflow::{Criterion, parse_criteria};
use atomic_core::worktree::Worktrees;
use atomic_durable::publication::{Acceptance, Candidate};
use atomic_durable::{Database, DurableRuntime, Durare};
use atomic_graph::sqlite::{ReadyInspection, SqliteStore};
use atomic_graph::store::{
    Actor, ClosePolicySource, Draft, EdgeKind, Evidence, GraphStore, Item, ItemClosePolicy, Report,
    Status, StoreError,
};
use atomic_graph::transactional_claim::ClaimNext;
use clap::{Subcommand, ValueEnum};
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::time::SystemTime;

#[derive(Debug, Subcommand)]
pub enum GraphCommand {
    /// List committed items ready to claim without changing the store.
    Ready {
        /// Maximum number of items to return (1 to 1000).
        #[arg(long, default_value_t = READY_LIMIT)]
        limit: usize,
    },
    /// Inspect one committed item and its dependencies.
    Show { id: String },
    /// Create a committed work item as the enrolled operator.
    Create {
        /// One-line title.
        title: String,
        /// Explicit item ID; otherwise a fresh short hash is used.
        #[arg(long)]
        id: Option<String>,
        /// Stable key for retrying this create; otherwise a fresh key is used.
        #[arg(long)]
        request_id: Option<String>,
        /// Body or acceptance criteria.
        #[arg(long, default_value = "")]
        body: String,
        /// Item kind, such as task or bug.
        #[arg(long, default_value = "task")]
        kind: String,
        /// Lower numbers come first in ready results.
        #[arg(long, default_value_t = 2)]
        priority: i32,
        /// Create a pinned epic whose children can be worked by `atomic run --graph-epic`.
        #[arg(long)]
        pinned: bool,
    },
    /// Add a committed edge between existing items.
    Link {
        from: String,
        kind: String,
        to: String,
    },
    /// Claim an item as the enrolled operator.
    Claim { id: String },
    /// Pin an open epic as the enrolled operator so a graph run can work its children.
    Pin { id: String },
    /// Release a failed graph run's epic binding after checking its terminal state.
    ReconcileFailed {
        /// The pinned epic bound to the failed run.
        epic: String,
        /// Exact failed run ID; a different active run is never displaced.
        #[arg(long)]
        run: String,
    },
    /// Close an item as the enrolled operator after checking its evidence policy.
    Close { id: String },
    /// Verify a recorded worktree attempt against an item's authorized branch.
    VerifyCommit {
        id: String,
        /// The graph run that owns the item's current claim.
        #[arg(long)]
        run: String,
        /// The recorded graph step, such as graph.00000.fix.
        #[arg(long)]
        step: String,
        /// The worktree attempt number, starting at 1.
        #[arg(long)]
        attempt: u32,
    },
    /// Set, inspect or clear a named item's close evidence requirements.
    Policy {
        #[command(subcommand)]
        action: GraphPolicyCommand,
    },
    /// Set or inspect human-approved executable criteria on one graph item.
    Criteria {
        #[command(subcommand)]
        action: GraphCriteriaCommand,
    },
    /// Import a beads JSONL export into this project's graph.
    Import {
        /// JSONL file, or `-` to read standard input.
        file: PathBuf,
        /// Show what would be imported without changing the graph.
        #[arg(long)]
        dry_run: bool,
    },
    /// Write this project's graph in beads JSONL format to standard output.
    Export,
    /// Search committed item titles, descriptions, or an exact item ID.
    Search {
        /// Literal phrase or exact item ID.
        query: String,
        /// Restrict results to one graph status, such as open or closed.
        #[arg(long)]
        status: Option<String>,
        /// Maximum number of results, from 1 to 100.
        #[arg(long, default_value_t = SEARCH_LIMIT)]
        limit: usize,
    },
    /// Rebuild the local FTS5 index from committed graph items.
    SearchRebuild,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum PolicyRequirement {
    Commit,
    VerifiedCommit,
}

impl From<PolicyRequirement> for Evidence {
    fn from(value: PolicyRequirement) -> Self {
        match value {
            PolicyRequirement::Commit => Evidence::Commit,
            PolicyRequirement::VerifiedCommit => Evidence::VerifiedCommit,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum GraphPolicyCommand {
    /// Require evidence before this item can be closed.
    Set {
        id: String,
        /// `commit` or `verified-commit`; repeat to require both.
        #[arg(long = "require", value_enum, required = true)]
        requires: Vec<PolicyRequirement>,
        /// Exact authorized branch for verified-commit, e.g. refs/heads/main.
        #[arg(long)]
        branch: Option<String>,
    },
    /// Show the effective item rule or the inherited legacy rule.
    Show { id: String },
    /// Remove this item's rule, restoring any legacy default.
    Clear { id: String },
}

#[derive(Debug, Subcommand)]
pub enum GraphCriteriaCommand {
    /// Replace one item's structured criteria with a JSON list.
    Set {
        id: String,
        /// JSON list file, or `-` to read standard input.
        #[arg(long)]
        file: PathBuf,
    },
    /// Show the structured criteria approved for one item.
    Show { id: String },
    /// Remove the structured criteria from one item.
    Clear { id: String },
}

/// What `atomic graph policy show <id> --json` prints, and the console's
/// API answers.
pub(crate) fn policy_json(id: &str, policy: Option<&ItemClosePolicy>) -> serde_json::Value {
    json!({
        "item_id": id,
        "policy": policy.map(|policy| json!({
            "requires": policy.requires.iter().map(|requirement| requirement.as_str()).collect::<Vec<_>>(),
            "authorized_branch": policy.authorized_branch,
            "source": match policy.source {
                ClosePolicySource::Item => "item",
                ClosePolicySource::LegacyGlobal => "legacy_global",
            },
            "set_by": policy.set_by,
        })),
    })
}

fn print_policy(id: &str, policy: Option<&ItemClosePolicy>, as_json: bool) -> anyhow::Result<()> {
    if as_json {
        println!("{}", serde_json::to_string(&policy_json(id, policy))?);
    } else if let Some(policy) = policy {
        let requirements = policy
            .requires
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let source = match policy.source {
            ClosePolicySource::Item => "item rule",
            ClosePolicySource::LegacyGlobal => "legacy rule",
        };
        match policy.authorized_branch.as_deref() {
            Some(branch) => println!("{id}: {requirements} on {branch} ({source})"),
            None => println!("{id}: {requirements} ({source})"),
        }
    } else {
        println!("{id}: no close policy");
    }
    Ok(())
}

fn policy_write(action: &GraphPolicyCommand) -> bool {
    matches!(
        action,
        GraphPolicyCommand::Set { .. } | GraphPolicyCommand::Clear { .. }
    )
}

fn criteria_write(action: &GraphCriteriaCommand) -> bool {
    matches!(
        action,
        GraphCriteriaCommand::Set { .. } | GraphCriteriaCommand::Clear { .. }
    )
}

fn read_criteria(path: &Path) -> anyhow::Result<Vec<Criterion>> {
    let mut source = String::new();
    if path == Path::new("-") {
        std::io::stdin()
            .read_to_string(&mut source)
            .context("read criteria JSON from standard input")?;
    } else {
        source = std::fs::read_to_string(path)
            .with_context(|| format!("read criteria JSON from {}", path.display()))?;
    }
    let value: serde_json::Value = serde_json::from_str(&source)
        .with_context(|| format!("parse criteria JSON from {}", path.display()))?;
    parse_criteria(&value).map_err(|error| anyhow::anyhow!("invalid criteria: {error}"))
}

fn print_criteria(
    id: &str,
    record: Option<&atomic_graph::store::ItemCriteria>,
    as_json: bool,
) -> anyhow::Result<()> {
    let value = criteria_json(id, record);
    if as_json {
        println!("{}", serde_json::to_string(&value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

/// What `atomic graph criteria show <id> --json` prints, and the console's
/// API answers.
pub(crate) fn criteria_json(
    id: &str,
    record: Option<&atomic_graph::store::ItemCriteria>,
) -> serde_json::Value {
    json!({
        "item_id": id,
        "criteria": record.map_or(&[][..], |record| record.criteria.as_slice()),
        "set_by": record.map(|record| record.set_by.as_str()),
    })
}

fn edge_kind(name: &str) -> anyhow::Result<EdgeKind> {
    use EdgeKind::*;
    let kinds = [
        Blocks,
        ParentChild,
        ConditionalBlocks,
        WaitFor,
        Related,
        DiscoveredFrom,
        RelatesTo,
        Duplicates,
        Supersedes,
        RepliesTo,
    ];
    kinds
        .into_iter()
        .find(|kind| kind.as_str() == name)
        .ok_or_else(|| anyhow::anyhow!("unknown graph edge kind {name:?}"))
}

fn fresh_request() -> anyhow::Result<String> {
    Ok(format!(
        "graph-cli-{}",
        atomic_core::credential::fresh_secret()?
    ))
}

fn graph_claim_step(step: &str, template: &str, repair_rounds: u64) -> Option<(String, String)> {
    let rest = step.strip_prefix("graph.")?;
    let (ordinal, name) = rest.split_once('.')?;
    if ordinal.len() != 5
        || !ordinal.bytes().all(|byte| byte.is_ascii_digit())
        || ordinal.parse::<usize>().ok()? >= 10_000
    {
        return None;
    }
    let base = format!("graph.{ordinal}.{template}");
    if name != template {
        let round = name.strip_prefix(template)?.strip_prefix(".repair.")?;
        let parsed = round.parse::<u64>().ok()?;
        if parsed == 0 || parsed > repair_rounds || parsed.to_string() != round {
            return None;
        }
    }
    Some((format!("graph.{ordinal}.claim"), base))
}

fn read_import(path: &Path) -> anyhow::Result<String> {
    let mut text = String::new();
    if path == Path::new("-") {
        std::io::stdin()
            .read_to_string(&mut text)
            .context("read beads JSONL from standard input")?;
    } else {
        text = std::fs::read_to_string(path)
            .with_context(|| format!("read beads JSONL from {}", path.display()))?;
    }
    Ok(text)
}

fn print_report(report: &Report, dry_run: bool, as_json: bool) -> anyhow::Result<()> {
    if as_json {
        println!(
            "{}",
            serde_json::to_string(&json!({
                "dry_run": dry_run,
                "items": report.items,
                "added": report.added,
                "unchanged": report.unchanged,
                "left_as_is": report.left_as_is.iter().map(|(id, why)| {
                    json!({"id": id, "reason": why.to_string()})
                }).collect::<Vec<_>>(),
                "dependencies_added": report.dependencies_added,
                "parents_set": report.parents_set,
                "notes_added": report.notes_added,
                "in_progress": report.in_progress,
                "external": report.external,
                "kept": report.kept,
            }))?
        );
    } else {
        let prefix = if dry_run { "dry run: " } else { "" };
        println!(
            "{prefix}{} item(s): {} added, {} unchanged, {} left as is",
            report.items,
            report.added.len(),
            report.unchanged.len(),
            report.left_as_is.len()
        );
    }
    Ok(())
}

fn item_json(item: &Item) -> serde_json::Value {
    json!({
        "id": item.id,
        "title": item.title,
        "body": item.body,
        "kind": item.kind,
        "priority": item.priority,
        "status": item.status.as_str(),
        "parent": item.parent,
        "trust": item.trust.as_str(),
        "created_by": item.created_by,
    })
}

fn ready_json(record: ReadyInspection) -> anyhow::Result<serde_json::Value> {
    let ReadyInspection {
        item,
        imported,
        note_count,
    } = record;
    let Some(mut value) = imported else {
        return Ok(item_json(&item));
    };
    let fields = value
        .as_object_mut()
        .context("imported graph item is not a JSON object")?;
    fields.insert("id".into(), json!(item.id));
    fields.insert("title".into(), json!(item.title));
    fields.insert("description".into(), json!(item.body));
    fields.insert("status".into(), json!(item.status.as_str()));
    fields.insert("priority".into(), json!(item.priority));
    fields.insert("issue_type".into(), json!(item.kind));
    let original_note = i64::from(
        fields
            .get("notes")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|note| !note.trim().is_empty()),
    );
    for key in [
        "_type",
        "parent_issue",
        "dependencies",
        "comments",
        "closed_at",
    ] {
        fields.remove(key);
    }
    // The pinned SQLite bd ready projection leaves these relation counts at
    // zero even when edges exist. Comments are hydrated and counted there.
    fields.insert("dependency_count".into(), json!(0));
    fields.insert("dependent_count".into(), json!(0));
    fields.insert(
        "comment_count".into(),
        json!((note_count - original_note).max(0)),
    );
    Ok(value)
}

/// How many ready items `atomic graph ready` lists without `--limit`.
pub(crate) const READY_LIMIT: usize = 100;

/// How many results `atomic graph search` gives without `--limit`.
pub(crate) const SEARCH_LIMIT: usize = 20;

/// Refused unless `limit` is one `atomic graph ready` takes.
pub(crate) fn check_ready_limit(limit: usize) -> anyhow::Result<()> {
    if !(1..=1000).contains(&limit) {
        bail!("--limit must be between 1 and 1000");
    }
    Ok(())
}

/// Refused unless `state`'s store is one the work-graph commands read.
fn sqlite_only(state: &ProjectState) -> anyhow::Result<()> {
    let database = crate::engine::database(state)?;
    if matches!(database, Database::Postgres { .. }) {
        bail!("work-graph commands currently require a SQLite project store");
    }
    Ok(())
}

/// The work graph, opened to inspect, as the commands that change nothing
/// open it.
pub(crate) async fn inspection_store(state: &ProjectState) -> anyhow::Result<SqliteStore> {
    sqlite_only(state)?;
    let path = state.database();
    let opened = SqliteStore::open_for_inspection(&path).await;
    opened.with_context(|| format!("open the work graph at {}", path.display()))
}

/// What `atomic graph ready --json` prints, and the console's API answers.
pub(crate) async fn ready_document(
    store: &SqliteStore,
    limit: usize,
) -> anyhow::Result<serde_json::Value> {
    let items = store
        .ready_for_inspection(limit)
        .await?
        .into_iter()
        .map(ready_json)
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(json!(items))
}

/// What `atomic graph show <id> --json` prints, and the console's API
/// answers; `None` when there is no such item.
pub(crate) async fn show_document(
    store: &SqliteStore,
    id: &str,
) -> anyhow::Result<Option<serde_json::Value>> {
    let Some((shown, edges, acceptance_criteria)) = store.show_with_edges(id.to_owned()).await?
    else {
        return Ok(None);
    };
    let mut value = item_json(&shown.item);
    value["acceptance_criteria"] = json!(acceptance_criteria);
    value["blocked_by"] = json!(shown.blocked_by);
    value["edges"] = json!(
        edges
            .iter()
            .map(|edge| json!({
                "kind": edge.kind, "to": edge.to
            }))
            .collect::<Vec<_>>()
    );
    value["notes"] = json!(
        shown
            .notes
            .iter()
            .map(|note| json!({
                "text": note.text, "author": note.author, "trust": note.trust.as_str()
            }))
            .collect::<Vec<_>>()
    );
    value["holder"] = shown
        .holder
        .map(|holder| {
            json!({
                "claimant": holder.claimant, "epoch": holder.epoch
            })
        })
        .unwrap_or(serde_json::Value::Null);
    Ok(Some(value))
}

/// Whether `atomic graph search` takes this phrase, status and limit: a
/// phrase of 1 to 256 bytes once trimmed, a status the graph knows, and 1
/// to 100 results, as the store requires.
pub(crate) fn search_is_valid(query: &str, status: Option<&str>, limit: usize) -> bool {
    let query = query.trim();
    let phrase = !query.is_empty() && query.len() <= 256;
    let known = match status {
        Some(status) => Status::parse(status).is_some(),
        None => true,
    };
    phrase && known && (1..=100).contains(&limit)
}

/// Refused, as `atomic graph show` refuses it, unless item `id` is in the
/// graph: what an item's criteria and close policy are read for.
pub(crate) async fn require_item(store: &SqliteStore, id: &str) -> anyhow::Result<()> {
    if show_document(store, id).await?.is_none() {
        return Err(not_found(id));
    }
    Ok(())
}

/// The error of an item `id` that is not in the graph.
pub(crate) fn not_found(id: &str) -> anyhow::Error {
    anyhow::anyhow!("graph item {id} not found")
}

/// What `atomic graph search --json` prints, and the console's API answers.
pub(crate) async fn search_document(
    store: &SqliteStore,
    query: &str,
    status: Option<&str>,
    limit: usize,
) -> anyhow::Result<serde_json::Value> {
    let hits = store.search_items(query, status, limit).await?;
    Ok(json!({"results": hits}))
}

pub async fn run(command: GraphCommand, state: &ProjectState, as_json: bool) -> anyhow::Result<()> {
    sqlite_only(state)?;
    let database = crate::engine::database(state)?;
    let path = state.database();
    let privileged = match &command {
        GraphCommand::Policy { action } => policy_write(action),
        GraphCommand::Criteria { action } => criteria_write(action),
        _ => matches!(
            &command,
            GraphCommand::Create { .. }
                | GraphCommand::Link { .. }
                | GraphCommand::Claim { .. }
                | GraphCommand::Pin { .. }
                | GraphCommand::ReconcileFailed { .. }
                | GraphCommand::Close { .. }
                | GraphCommand::VerifyCommit { .. }
                | GraphCommand::Import { dry_run: false, .. }
                | GraphCommand::SearchRebuild
        ),
    };
    let store = if privileged {
        SqliteStore::open_authorized(
            &path,
            SystemTime::now,
            crate::gates::operator_credential(state)?,
        )
        .with_context(|| format!("open the work graph at {}", path.display()))?
    } else {
        inspection_store(state).await?
    };
    let actor = if privileged {
        Actor::human("operator")
    } else {
        Actor::agent("atomic graph CLI")
    };
    match command {
        GraphCommand::Ready { limit } => {
            check_ready_limit(limit)?;
            if as_json {
                let items = ready_document(&store, limit).await?;
                println!("{}", serde_json::to_string(&items)?);
            } else {
                let items = store.ready(actor, limit).await?;
                for item in items {
                    println!(
                        "{}\t{}\t{}",
                        item.id,
                        json!(item.title),
                        item.status.as_str()
                    );
                }
            }
            Ok(())
        }
        GraphCommand::Show { id } => {
            let value = show_document(&store, &id)
                .await?
                .ok_or_else(|| not_found(&id))?;
            if as_json {
                println!("{}", serde_json::to_string(&value)?);
            } else {
                println!("{}", serde_json::to_string_pretty(&value)?);
            }
            Ok(())
        }
        GraphCommand::Create {
            title,
            id,
            request_id,
            body,
            kind,
            priority,
            pinned,
        } => {
            let request = match request_id {
                Some(request) if !request.is_empty() && request.len() <= 128 => request,
                Some(_) => bail!("--request-id must contain 1 to 128 bytes"),
                None => fresh_request()?,
            };
            let id = match id {
                Some(id) => id,
                None => store
                    .created_item_id_for_request(&request)
                    .await?
                    .unwrap_or_else(|| {
                        atomic_graph::sqlite::hash_id("graph-cli", request.as_bytes())
                    }),
            };
            let mut draft = Draft::new(&id, &title);
            draft.body = body;
            draft.kind = kind;
            draft.priority = priority;
            if pinned {
                if draft.kind != "epic" {
                    bail!("--pinned requires --kind epic");
                }
                draft.status = Status::Pinned;
            }
            let item = store.create_item(actor, request, draft).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({"id":item.id,"title":item.title,
                    "status":item.status.as_str(),"trust":item.trust.as_str(),"created_by":item.created_by}))?
                );
            } else {
                println!("{}", item.id);
            }
            Ok(())
        }
        GraphCommand::Link { from, kind, to } => {
            let kind = edge_kind(&kind)?;
            store
                .add_edge(actor, from.clone(), kind, to.clone())
                .await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({"from":from,"kind":kind.as_str(),"to":to}))?
                );
            } else {
                println!("linked {from} {} {to}", kind.as_str());
            }
            Ok(())
        }
        GraphCommand::Claim { id } => {
            let lease = store
                .claim(actor, String::new(), id.clone(), Duration::from_secs(900))
                .await?
                .ok_or_else(|| anyhow::anyhow!("item {id} is unavailable to claim"))?;
            if as_json {
                println!("{}", serde_json::to_string(&lease)?);
            } else {
                println!("claimed {} at epoch {}", lease.item_id, lease.epoch);
            }
            Ok(())
        }
        GraphCommand::Pin { id } => {
            store.set_status(actor, id.clone(), Status::Pinned).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({"id":id,"status":"pinned"}))?
                );
            } else {
                println!("pinned {id}");
            }
            Ok(())
        }
        GraphCommand::ReconcileFailed { epic, run } => {
            store.reconcile_failed_epic_run(&epic, &run).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(
                        &json!({"epic":epic,"failed_run":run,"binding":"released"})
                    )?
                );
            } else {
                println!("released failed run {run} from epic {epic}");
            }
            Ok(())
        }
        GraphCommand::Close { id } => {
            store.set_status(actor, id.clone(), Status::Closed).await?;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({"id":id,"status":"closed"}))?
                );
            } else {
                println!("closed {id}");
            }
            Ok(())
        }
        GraphCommand::VerifyCommit {
            id,
            run,
            step,
            attempt,
        } => {
            let rt = Durare::open(
                &database,
                None,
                LAYOUT_VERSION,
                &crate::engine::store_project(state)?,
            )
            .await?;
            let record = rt
                .own_run_record(&run)
                .await?
                .ok_or_else(|| anyhow::anyhow!("no graph run {run} in this project"))?;
            if record.workflow != GRAPH_PIPELINE {
                bail!("run {run} is not a graph epic run");
            }
            if record.version != LAYOUT_VERSION {
                bail!(
                    "run {run} uses layout {}; verify it with the matching atomic binary",
                    record.version
                );
            }
            let frozen: GraphPipelineRun = serde_json::from_value(record.input)
                .with_context(|| format!("read frozen graph run {run}"))?;
            let template = match frozen.run.pipeline.steps.as_slice() {
                [Step::Atom(template)] if template.worktree => template,
                _ => bail!("graph run {run} has no one-step worktree template"),
            };
            let (claim_step, base_step) = graph_claim_step(
                &step,
                &template.id,
                template.review.as_ref().map_or(1, |review| review.rounds),
            )
            .ok_or_else(|| anyhow::anyhow!("step {step} is not a generated step in run {run}"))?;
            let parent_steps = rt.steps(&run).await?;
            let claim = parent_steps
                .iter()
                .find(|record| record.name == claim_step)
                .and_then(|record| record.output.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!("step {claim_step} has no completed claim checkpoint")
                })?;
            let ClaimNext::Claimed { item, lease } = serde_json::from_value(claim)
                .with_context(|| format!("read claim checkpoint {claim_step}"))?
            else {
                bail!("step {claim_step} did not claim an item");
            };
            if item.id != id || lease.item_id != id || lease.claimant != run {
                bail!("step {claim_step} did not claim item {id} for run {run}");
            }
            let evidence_run = if frozen.lanes > 1 {
                let ordinal = claim_step
                    .strip_prefix("graph.")
                    .and_then(|tail| tail.strip_suffix(".claim"))
                    .ok_or_else(|| anyhow::anyhow!("invalid graph claim step {claim_step}"))?;
                let child_step = format!("graph.{ordinal}.child");
                let child_id = parent_steps
                    .iter()
                    .find(|record| record.name == child_step)
                    .and_then(|record| record.output.as_ref())
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("step {child_step} has no child run"))?;
                if !child_id.starts_with(&format!("{run}-")) {
                    bail!("step {child_step} does not link a child of {run}");
                }
                let child = rt
                    .own_run_record(child_id)
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("graph lane child {child_id} is absent"))?;
                if child.workflow != GRAPH_LANE
                    || child.version != LAYOUT_VERSION
                    || child.input["claim"]["parent"] != run
                    || child.input["claim"]["ordinal"] != ordinal.parse::<usize>()?
                    || child.input["claim"]["item"] != serde_json::to_value(&item)?
                    || child.input["claim"]["lease"] != serde_json::to_value(&lease)?
                {
                    bail!("graph lane child {child_id} differs from its parent claim");
                }
                child_id.to_owned()
            } else {
                run.clone()
            };
            let steps = rt.steps(&evidence_run).await?;
            let release_step = format!("{base_step}.review.claim.release");
            let lease = if let Some(release) =
                steps.iter().find(|record| record.name == release_step)
            {
                let released_epoch: i64 =
                    serde_json::from_value(release.output.clone().ok_or_else(|| {
                        anyhow::anyhow!("step {release_step} has no completed release checkpoint")
                    })?)
                    .with_context(|| format!("read release checkpoint {release_step}"))?;
                let prefix = format!("{base_step}.review.claim.reclaim.");
                let mut reclaimed = Vec::new();
                for record in &steps {
                    let Some(suffix) = record.name.strip_prefix(&prefix) else {
                        continue;
                    };
                    let Ok(occurrence) = suffix.parse::<u64>() else {
                        continue;
                    };
                    if occurrence.to_string() != suffix {
                        continue;
                    }
                    if let Some(value) = record.output.as_ref().filter(|value| !value.is_null()) {
                        let token: atomic_graph::store::Lease =
                            serde_json::from_value(value.clone()).with_context(|| {
                                format!("read re-claim checkpoint {}", record.name)
                            })?;
                        reclaimed.push(token);
                    }
                }
                let [token] = reclaimed.as_slice() else {
                    bail!("run {run} has no unique completed re-claim for {step}");
                };
                if token.item_id != id
                    || token.claimant != run
                    || token.epoch <= released_epoch
                    || released_epoch <= lease.epoch
                {
                    bail!("run {run}'s review re-claim does not match item {id}");
                }
                token.clone()
            } else {
                lease
            };
            let accepted_step = format!("{base_step}.accepted");
            let value = steps
                .iter()
                .find(|record| record.name == accepted_step)
                .and_then(|record| record.output.clone())
                .ok_or_else(|| {
                    anyhow::anyhow!("step {accepted_step} has no completed acceptance")
                })?;
            let accepted: Acceptance = serde_json::from_value(value)
                .with_context(|| format!("read acceptance checkpoint {accepted_step}"))?;
            if !accepted.accepted {
                bail!("step {accepted_step} did not accept a candidate");
            }
            let repair_rounds = template.review.as_ref().map_or(1, |review| review.rounds);
            let turn_steps = std::iter::once(format!("{base_step}.turn"))
                .chain((1..=repair_rounds).map(|round| format!("{base_step}.repair.{round}.turn")));
            let mut candidates = Vec::new();
            for turn_step in turn_steps {
                let Some(value) = steps
                    .iter()
                    .find(|record| record.name == turn_step)
                    .and_then(|record| record.output.as_ref())
                    .and_then(|value| value.get("Candidate"))
                else {
                    continue;
                };
                let candidate: Candidate = serde_json::from_value(value.clone())
                    .with_context(|| format!("read candidate checkpoint {turn_step}"))?;
                if accepted.candidate == candidate.id && accepted.digest == candidate.digest {
                    candidates.push(candidate);
                }
            }
            let [candidate] = candidates.as_slice() else {
                bail!(
                    "run {run} does not have exactly one checkpointed accepted candidate for {step}"
                );
            };
            let shown = store
                .show(Actor::agent("atomic graph CLI"), id.clone())
                .await?
                .ok_or_else(|| anyhow::anyhow!("no graph item {id}"))?;
            if shown.item.parent.as_deref() != Some(frozen.epic.as_str()) {
                bail!("item {id} is not a direct child of run {run}'s epic");
            }
            let fixture = frozen.run.pipeline.fixture.ok_or_else(|| {
                anyhow::anyhow!("graph run {run} has no frozen repository fixture")
            })?;
            let repo = Git::find()?.repo(&fixture.snapshot).without_filters()?;
            let worktrees = Worktrees::new(repo, fixture.worktrees);
            if worktrees.base(&evidence_run)?.as_deref() != Some(fixture.commit.as_str()) {
                bail!("graph run {run}'s pinned Git base differs from its frozen fixture");
            }
            let step_commit = worktrees
                .recorded_step_commit(&evidence_run, &step, attempt)?
                .ok_or_else(|| anyhow::anyhow!("no recorded Git attempt {attempt} for {step}"))?;
            if candidate
                .proposal
                .metadata
                .get("commit")
                .and_then(serde_json::Value::as_str)
                != Some(step_commit.commit.as_str())
                || candidate
                    .proposal
                    .metadata
                    .get("base")
                    .and_then(serde_json::Value::as_str)
                    != Some(step_commit.base.as_str())
                || candidate
                    .proposal
                    .metadata
                    .get("commit_ref")
                    .and_then(serde_json::Value::as_str)
                    != Some(step_commit.reference.as_str())
            {
                bail!("Git attempt {attempt} does not match the step's checkpointed Git record");
            }
            if frozen.lanes > 1 {
                store
                    .link_verified_child_commit(
                        lease,
                        &worktrees,
                        &run,
                        &evidence_run,
                        &step_commit,
                    )
                    .await?;
            } else {
                store
                    .link_verified_commit(lease, &worktrees, &run, &step_commit)
                    .await?;
            }
            let sha = step_commit.commit;
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "id": id,
                        "run": run,
                        "step": step,
                        "attempt": attempt,
                        "sha": sha,
                        "verified": true,
                    }))?
                );
            } else {
                println!("verified commit {sha} for {id} on its authorized branch");
            }
            Ok(())
        }
        GraphCommand::Policy { action } => {
            let id = match action {
                GraphPolicyCommand::Set {
                    id,
                    requires,
                    branch,
                } => {
                    let requirements = requires.into_iter().map(Evidence::from).collect();
                    store
                        .set_item_close_policy(actor, id.clone(), requirements, branch)
                        .await?;
                    id
                }
                GraphPolicyCommand::Show { id } => {
                    require_item(&store, &id).await?;
                    id
                }
                GraphPolicyCommand::Clear { id } => {
                    store
                        .set_item_close_policy(actor, id.clone(), Vec::new(), None)
                        .await?;
                    id
                }
            };
            let policy = store.item_close_policy(&id).await?;
            print_policy(&id, policy.as_ref(), as_json)
        }
        GraphCommand::Criteria { action } => {
            let id = match action {
                GraphCriteriaCommand::Set { id, file } => {
                    let criteria = read_criteria(&file)?;
                    store.set_item_criteria(actor, id.clone(), criteria).await?;
                    id
                }
                GraphCriteriaCommand::Show { id } => {
                    require_item(&store, &id).await?;
                    id
                }
                GraphCriteriaCommand::Clear { id } => {
                    store
                        .set_item_criteria(actor, id.clone(), Vec::new())
                        .await?;
                    id
                }
            };
            let record = store.item_criteria(&id).await?;
            print_criteria(&id, record.as_ref(), as_json)
        }
        GraphCommand::Import { file, dry_run } => {
            let jsonl = read_import(&file)?;
            let report = match store.import(actor, jsonl, dry_run).await {
                Ok(report) => report,
                Err(StoreError::ImportDryRun(report)) if dry_run => *report,
                Err(error) => return Err(error.into()),
            };
            print_report(&report, dry_run, as_json)
        }
        GraphCommand::Export => {
            let jsonl = store.export(actor).await?;
            if as_json {
                println!("{}", serde_json::to_string(&json!({"jsonl": jsonl}))?);
            } else {
                print!("{jsonl}");
            }
            Ok(())
        }
        GraphCommand::Search {
            query,
            status,
            limit,
        } => {
            if as_json {
                let found = search_document(&store, &query, status.as_deref(), limit).await?;
                println!("{}", serde_json::to_string(&found)?);
            } else {
                let hits = store.search_items(&query, status.as_deref(), limit).await?;
                for hit in hits {
                    println!(
                        "{} [{}] {} — {}",
                        hit.id,
                        hit.status,
                        hit.title.replace(['\n', '\r'], " "),
                        hit.excerpt
                    );
                }
            }
            Ok(())
        }
        GraphCommand::SearchRebuild => {
            store.rebuild_search_index(actor).await?;
            if as_json {
                println!("{}", serde_json::to_string(&json!({"rebuilt":true}))?);
            } else {
                println!("rebuilt graph search index");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::graph_claim_step;

    #[test]
    fn verified_step_names_bind_to_one_generated_claim() {
        assert_eq!(
            graph_claim_step("graph.00042.fix", "fix", 2),
            Some(("graph.00042.claim".into(), "graph.00042.fix".into()))
        );
        assert_eq!(
            graph_claim_step("graph.00042.fix.repair.1", "fix", 2),
            Some(("graph.00042.claim".into(), "graph.00042.fix".into()))
        );
        for wrong in [
            "fix",
            "graph.42.fix",
            "graph.10000.fix",
            "graph.00042.other",
            "graph.00042.fix.turn",
            "graph.00042.fix.repair.0",
            "graph.00042.fix.repair.3",
            "graph.00042.fix.repair.01",
            "graph.00042.fix.repair.1.turn",
            "graph.00042/../fix",
        ] {
            assert!(graph_claim_step(wrong, "fix", 2).is_none(), "{wrong}");
        }
    }
}
