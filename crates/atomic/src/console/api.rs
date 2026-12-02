// SPDX-License-Identifier: Apache-2.0

//! The console's read API, `/api/v0`: what the project's store holds, in the
//! same JSON as the matching `--json` command, each answer made by the code
//! that command prints.
//!
//! | Request | The same as |
//! | --- | --- |
//! | `GET /api/v0/runs[?limit=N]` | `atomic runs list --json [--limit N]` |
//! | `GET /api/v0/runs/<run-id>` | `atomic runs show <run-id> --json`, its steps' times and usage included |
//! | `GET /api/v0/gates[?all=true]` | `atomic gates list --json [--all]` |
//! | `GET /api/v0/parks` | `atomic parks list --json` |
//! | `GET /api/v0/graph/ready[?limit=N]` | `atomic graph ready --json [--limit N]` |
//! | `GET /api/v0/graph/items/<id>` | `atomic graph show <id> --json` |
//! | `GET /api/v0/graph/items/<id>/criteria` | `atomic graph criteria show <id> --json` |
//! | `GET /api/v0/graph/items/<id>/policy` | `atomic graph policy show <id> --json` |
//! | `GET /api/v0/graph/search?q=<phrase>[&status=S][&limit=N]` | `atomic graph search <phrase> --json [--status S] [--limit N]` |
//! | `GET /api/v0/goals` | `atomic goals list --json` |
//! | `GET /api/v0/goals/<name>` | `atomic goals show <name> --json` |
//! | `GET /api/v0/definitions` | `atomic definitions --json` |
//! | `GET /api/v0/evals[?atom=A][&limit=N]` | `atomic evals list --json [--atom A] [--limit N]` |
//! | `GET /api/v0/config[?profile=P]` | `atomic config --json [--profile P]`, with the other flags this process was started with |
//!
//! An error the command would report is answered with the document its
//! `--json` prints, `{"error": {kind, description, action}}`: status 404 for
//! a run or a graph item that is not there, 400 for a `limit`, phrase or
//! status the command refuses, 500 for any other. A request
//! the API cannot read, an unknown or repeated parameter or a path segment
//! that is not percent-encoded UTF-8, gets 400 (`console.bad_request`), and
//! an unknown path 404 (`console.no_endpoint`). Each answer carries an
//! `ETag` of its body; a request whose `If-None-Match` names it gets 304 and
//! no body, so a page can poll.

use crate::engine::EngineArgs;
use crate::failure::{self, Failure};
use atomic_core::state::ProjectState;
use atomic_durable::Durare;
use atomic_durable::gate::Verdict;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// What the API reads, for one project.
pub struct Api {
    state: ProjectState,
    engine: EngineArgs,
    /// Whether this process could decide, and when that was last found:
    /// what the session's page polls, without reading the operator's
    /// credential each time.
    lately: Mutex<Option<(std::time::Instant, Result<(), String>)>>,
    /// The store, opened at the first request that needs it; one that cannot
    /// be opened is tried again at the next.
    store: Mutex<Option<Arc<Durare>>>,
    /// The last definitions listing, with the fingerprint of the files it
    /// was made from: answered again while they are unchanged.
    definitions: Arc<Mutex<Option<(crate::definitions::Fingerprint, Value)>>>,
    /// The last eval reports listing, with the fingerprint of the records
    /// and the query it was made for.
    evals: Arc<Mutex<Option<EvalsListed>>>,
}

/// A kept listing of eval reports: the records' fingerprint, the atom and
/// limit asked for, and the document.
type EvalsListed = (
    crate::eval_reports::Fingerprint,
    Option<String>,
    usize,
    Value,
);

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("state", &self.state)
            .field("engine", &self.engine)
            .finish_non_exhaustive()
    }
}

/// Why a request got no document.
#[derive(Debug)]
pub enum Refused {
    /// The request itself: status 400 or 404, with a failure of the API's.
    Request(StatusCode, Failure),
    /// What the matching command would report, with its status.
    Command(StatusCode, anyhow::Error),
}

impl Refused {
    fn bad(description: impl Into<String>) -> Self {
        Self::Request(
            StatusCode::BAD_REQUEST,
            Failure::new(
                "console.bad_request",
                description,
                "see the read API's endpoints and parameters in atomic's CLI reference",
            ),
        )
    }

    fn no_endpoint() -> Self {
        Self::Request(
            StatusCode::NOT_FOUND,
            Failure::new(
                "console.no_endpoint",
                "no such API endpoint",
                "see the read API's endpoints in atomic's CLI reference",
            ),
        )
    }

    /// The status and the `--json` error document.
    pub fn answer(&self) -> (StatusCode, Value) {
        match self {
            Self::Request(status, failure) => (*status, failure::document(failure)),
            Self::Command(status, e) => (*status, failure::document(&failure::analyze(e))),
        }
    }
}

/// Refused with 404, as the item's own page is, unless item `id` is in the
/// graph; a store that fails to say is the process's error, 500.
async fn known_item(store: &atomic_graph::sqlite::SqliteStore, id: &str) -> Result<(), Refused> {
    match crate::graph::show_document(store, id).await? {
        Some(_) => Ok(()),
        None => Err(Refused::Command(
            StatusCode::NOT_FOUND,
            crate::graph::not_found(id),
        )),
    }
}

impl From<anyhow::Error> for Refused {
    fn from(e: anyhow::Error) -> Self {
        Self::Command(StatusCode::INTERNAL_SERVER_ERROR, e)
    }
}

/// `text` with its percent-escapes decoded: `None` for a malformed escape or
/// a result that is not UTF-8.
fn decoded(text: &str) -> Option<String> {
    decoded_bytes(text.as_bytes())
}

/// A query's name or value decoded, `+` as a space: `None` for a malformed
/// escape or a result that is not UTF-8.
fn decoded_form(text: &str) -> Option<String> {
    let spaced: Vec<u8> = text
        .bytes()
        .map(|b| if b == b'+' { b' ' } else { b })
        .collect();
    decoded_bytes(&spaced)
}

fn decoded_bytes(bytes: &[u8]) -> Option<String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The parameters of `query`, each named in `allowed` at most once, each
/// name and value percent-encoded UTF-8.
pub(crate) fn parameters(
    query: Option<&str>,
    allowed: &[&str],
) -> Result<BTreeMap<String, String>, Refused> {
    let mut out = BTreeMap::new();
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let (Some(name), Some(value)) = (decoded_form(name), decoded_form(value)) else {
            return Err(Refused::bad(
                "a query parameter is not percent-encoded UTF-8",
            ));
        };
        if !allowed.contains(&name.as_ref()) {
            return Err(Refused::bad(format!(
                "this endpoint takes no parameter {name:?}"
            )));
        }
        let repeated = out.insert(name.clone(), value).is_some();
        if repeated {
            return Err(Refused::bad(format!(
                "the parameter {name:?} is given twice"
            )));
        }
    }
    Ok(out)
}

/// The whole number `name` gives, or `default` without one.
fn number(given: &BTreeMap<String, String>, name: &str, default: usize) -> Result<usize, Refused> {
    match given.get(name) {
        None => Ok(default),
        Some(n) => n
            .parse()
            .map_err(|_| Refused::bad(format!("{name} must be a whole number, not {n:?}"))),
    }
}

impl Api {
    /// The API for the project whose state is `state`; its configuration is
    /// resolved with `engine`, the flags this process was started with.
    pub fn new(state: ProjectState, engine: EngineArgs) -> Self {
        Self {
            state,
            engine,
            lately: Mutex::new(None),
            store: Mutex::new(None),
            definitions: Arc::new(Mutex::new(None)),
            evals: Arc::new(Mutex::new(None)),
        }
    }

    /// [`decisions`], as found within the last [`DECISIONS_LATELY`]: the
    /// session's page polls it, and a keyring is not read on every poll. A
    /// decision itself always finds it afresh.
    pub fn decisions_lately(&self) -> Result<(), String> {
        let Ok(mut lately) = self.lately.lock() else {
            return decisions(&self.state);
        };
        if let Some((at, found)) = lately.as_ref()
            && at.elapsed() < DECISIONS_LATELY
        {
            return found.clone();
        }
        let found = decisions(&self.state);
        *lately = Some((std::time::Instant::now(), found.clone()));
        found
    }

    /// The project's store, as `atomic runs show` opens it.
    async fn store(&self) -> Result<Arc<Durare>, Refused> {
        let poisoned = || anyhow::anyhow!("the console's store is unusable");
        if let Some(rt) = self.store.lock().map_err(|_| poisoned())?.clone() {
            return Ok(rt);
        }
        let rt = Arc::new(crate::show::open_store(&self.state).await?);
        let mut slot = self.store.lock().map_err(|_| poisoned())?;
        Ok(slot.get_or_insert(rt).clone())
    }

    /// The document `GET path?query` answers with.
    pub async fn document(&self, path: &str, query: Option<&str>) -> Result<Value, Refused> {
        let Some(rest) = path.strip_prefix("/api/v0/") else {
            return Err(Refused::no_endpoint());
        };
        let segments: Vec<String> = rest
            .split('/')
            .map(|s| {
                decoded(s)
                    .ok_or_else(|| Refused::bad("a path segment is not percent-encoded UTF-8"))
            })
            .collect::<Result<_, _>>()?;
        let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
        // Parameters are refused where an endpoint takes none.
        let none = |query| parameters(query, &[]).map(|_| ());
        match segments.as_slice() {
            ["runs"] => {
                let given = parameters(query, &["limit"])?;
                let limit = number(&given, "limit", crate::show::LIST_LIMIT)?;
                crate::show::check_list_limit(limit)
                    .map_err(|e| Refused::Command(StatusCode::BAD_REQUEST, e))?;
                let rt = self.store().await?;
                Ok(crate::show::listed(&rt, limit).await?)
            }
            ["runs", id] if !id.is_empty() => {
                none(query)?;
                let rt = self.store().await?;
                match crate::show::gather(&rt, id).await? {
                    Some(doc) => Ok(doc),
                    None => Err(Refused::Command(
                        StatusCode::NOT_FOUND,
                        crate::show::not_found(&self.state, id)?.into(),
                    )),
                }
            }
            ["gates"] => {
                let given = parameters(query, &["all"])?;
                let all = match given.get("all").map(String::as_str) {
                    None | Some("false") => false,
                    Some("true") => true,
                    Some(other) => {
                        return Err(Refused::bad(format!("all is true or false, not {other:?}")));
                    }
                };
                let rt = self.store().await?;
                Ok(serde_json::to_value(crate::gates::listed(&rt, all).await?)
                    .map_err(anyhow::Error::from)?)
            }
            ["parks"] => {
                none(query)?;
                let rt = self.store().await?;
                Ok(serde_json::to_value(
                    atomic_durable::release::waiting(&*rt)
                        .await
                        .map_err(anyhow::Error::from)?,
                )
                .map_err(anyhow::Error::from)?)
            }
            ["graph", "ready"] => {
                let given = parameters(query, &["limit"])?;
                let limit = number(&given, "limit", crate::graph::READY_LIMIT)?;
                crate::graph::check_ready_limit(limit)
                    .map_err(|e| Refused::Command(StatusCode::BAD_REQUEST, e))?;
                let store = crate::graph::inspection_store(&self.state).await?;
                Ok(crate::graph::ready_document(&store, limit).await?)
            }
            ["graph", "items", id] if !id.is_empty() => {
                none(query)?;
                let store = crate::graph::inspection_store(&self.state).await?;
                match crate::graph::show_document(&store, id).await? {
                    Some(doc) => Ok(doc),
                    None => Err(Refused::Command(
                        StatusCode::NOT_FOUND,
                        crate::graph::not_found(id),
                    )),
                }
            }
            ["graph", "items", id, "renderer-runs"] if !id.is_empty() => {
                none(query)?;
                let graph = crate::graph::inspection_store(&self.state).await?;
                known_item(&graph, id).await?;
                let rt = self.store().await?;
                Ok(
                    serde_json::to_value(crate::renderer_inspect::runs_for_item(&rt, id).await?)
                        .map_err(anyhow::Error::from)?,
                )
            }
            ["graph", "items", id, "criteria"] if !id.is_empty() => {
                none(query)?;
                use atomic_graph::store::GraphStore;
                let store = crate::graph::inspection_store(&self.state).await?;
                known_item(&store, id).await?;
                let record = store.item_criteria(id).await.map_err(anyhow::Error::from)?;
                Ok(crate::graph::criteria_json(id, record.as_ref()))
            }
            ["graph", "items", id, "policy"] if !id.is_empty() => {
                none(query)?;
                use atomic_graph::store::GraphStore;
                let store = crate::graph::inspection_store(&self.state).await?;
                known_item(&store, id).await?;
                let policy = store
                    .item_close_policy(id)
                    .await
                    .map_err(anyhow::Error::from)?;
                Ok(crate::graph::policy_json(id, policy.as_ref()))
            }
            ["graph", "search"] => {
                let given = parameters(query, &["q", "status", "limit"])?;
                let Some(phrase) = given.get("q") else {
                    return Err(Refused::bad(
                        "graph search needs q, the phrase or id to find",
                    ));
                };
                let limit = number(&given, "limit", crate::graph::SEARCH_LIMIT)?;
                let status = given.get("status").map(String::as_str);
                // What the search refuses is the request's doing: answered
                // with the command's error, as a bad request.
                let refused = !crate::graph::search_is_valid(phrase, status, limit);
                let store = crate::graph::inspection_store(&self.state).await?;
                match crate::graph::search_document(&store, phrase, status, limit).await {
                    Ok(found) => Ok(found),
                    Err(e) if refused => Err(Refused::Command(StatusCode::BAD_REQUEST, e)),
                    Err(e) => Err(e.into()),
                }
            }
            ["goals"] => {
                none(query)?;
                let store = crate::goals::inspection_store(&self.state).await?;
                Ok(crate::goals::list_document(&store).await?)
            }
            ["goals", name] if !name.is_empty() => {
                none(query)?;
                let store = crate::goals::inspection_store(&self.state).await?;
                Ok(crate::goals::show_document(&store, name).await?)
            }
            ["definitions"] => {
                none(query)?;
                let (root, kept) = (self.state.root().to_owned(), self.definitions.clone());
                let doc = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
                    // A listing from the same files is the same listing.
                    let print = crate::definitions::fingerprint(&root)?;
                    if let Some((made, doc)) = &*kept.lock().unwrap_or_else(|e| e.into_inner())
                        && *made == print
                    {
                        return Ok(doc.clone());
                    }
                    let doc = crate::definitions::listed(&root)?;
                    *kept.lock().unwrap_or_else(|e| e.into_inner()) = Some((print, doc.clone()));
                    Ok(doc)
                })
                .await
                .map_err(anyhow::Error::from)??;
                Ok(doc)
            }
            ["evals"] => {
                let given = parameters(query, &["atom", "limit"])?;
                let limit = number(&given, "limit", crate::eval_reports::LIST_LIMIT)?;
                crate::eval_reports::check_limit(limit)
                    .map_err(|e| Refused::Command(StatusCode::BAD_REQUEST, e))?;
                let (state, atom) = (self.state.clone(), given.get("atom").cloned());
                let kept = self.evals.clone();
                let doc = tokio::task::spawn_blocking(move || -> anyhow::Result<Value> {
                    // The same records, asked the same way, list the same.
                    let print = crate::eval_reports::fingerprint(&state)?;
                    if let Some((made, a, l, doc)) =
                        &*kept.lock().unwrap_or_else(|e| e.into_inner())
                        && *made == print
                        && *a == atom
                        && *l == limit
                    {
                        return Ok(doc.clone());
                    }
                    let doc = crate::eval_reports::listed(&state, atom.as_deref(), limit)?;
                    *kept.lock().unwrap_or_else(|e| e.into_inner()) =
                        Some((print, atom, limit, doc.clone()));
                    Ok(doc)
                })
                .await
                .map_err(anyhow::Error::from)??;
                Ok(doc)
            }
            ["config"] => {
                let given = parameters(query, &["profile"])?;
                let (mut engine, root) = (self.engine.clone(), self.state.root().to_owned());
                // Another profile's settings, for the page to show: what
                // `atomic config --profile <name>` prints. Nothing this
                // process runs changes.
                let other = given.get("profile").cloned();
                if other.is_some() {
                    engine.profile = other.clone();
                }
                let answered = tokio::task::spawn_blocking(move || {
                    // Only a profile the project's files do not have; a
                    // listing that fails is the process's error, not the request's.
                    let refused = other.as_ref().is_some_and(|name| {
                        crate::settings::profile_names(&crate::settings::config_dir(&root))
                            .is_ok_and(|names| !names.contains(name))
                    });
                    (
                        crate::settings::config_document(&engine, Some(&root)),
                        refused,
                    )
                })
                .await
                .map_err(anyhow::Error::from)?;
                match answered {
                    (Ok(doc), _) => Ok(doc),
                    // A profile the project does not have is the request's doing.
                    (Err(e), true) => Err(Refused::Command(StatusCode::BAD_REQUEST, e)),
                    (Err(e), false) => Err(e.into()),
                }
            }
            _ => Err(Refused::no_endpoint()),
        }
    }
}

/// A gate decision the console's page sends: the command id it made for
/// this decision, the proposal digest it showed, and a comment or answer.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)] // a decision's own fields only
struct Deciding {
    command_id: String,
    proposal: String,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    answer: Option<Value>,
}

/// A park release the console's page sends.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)] // a release's own fields only
struct ReleasingPark {
    command_id: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    tokens: Option<i64>,
    #[serde(default)]
    minutes: Option<f64>,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    comment: Option<String>,
}

/// What a decision acts on: a gate or a park, by its id.
#[derive(Debug)]
pub struct Target {
    id: String,
    action: Action,
}

/// What a decision does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Approve,
    Reject,
    Answer,
    Release,
}

/// The decision `POST path` asks for: `/api/v0/gates/<id>/approve`,
/// `…/reject` or `…/answer`, or `/api/v0/parks/<id>/release`; `None` for
/// any other path, which takes no `POST`.
pub fn decision_target(path: &str) -> Result<Option<Target>, Refused> {
    let Some(rest) = path.strip_prefix("/api/v0/") else {
        return Ok(None);
    };
    let segments: Vec<String> = rest
        .split('/')
        .map(|s| {
            decoded(s).ok_or_else(|| Refused::bad("a path segment is not percent-encoded UTF-8"))
        })
        .collect::<Result<_, _>>()?;
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let (id, action) = match segments.as_slice() {
        ["gates", id, "approve"] => (*id, Action::Approve),
        ["gates", id, "reject"] => (*id, Action::Reject),
        ["gates", id, "answer"] => (*id, Action::Answer),
        ["parks", id, "release"] => (*id, Action::Release),
        _ => return Ok(None),
    };
    if id.is_empty() {
        return Ok(None);
    }
    Ok(Some(Target {
        id: id.to_owned(),
        action,
    }))
}

/// How long what [`decisions`] found is said again before it is found
/// afresh, for the session's page.
const DECISIONS_LATELY: std::time::Duration = std::time::Duration::from_secs(30);

/// The most a decision's body may take: an answer's bound, and room for the
/// rest.
pub const MAX_BODY: usize = crate::gates::MAX_ANSWER_BYTES + 16 * 1024;

/// Whether this process can decide as the local operator, and if not, why:
/// only where atomic has verified that atoms' commands cannot reach the
/// operator's credential, and with that credential enrolled here.
pub fn decisions(state: &ProjectState) -> Result<(), String> {
    atomic_core::credential::protected_platform().map_err(|e| e.to_string())?;
    crate::gates::operator_credential(state)
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

impl Refused {
    fn unavailable(why: String) -> Self {
        Self::Request(
            StatusCode::FORBIDDEN,
            Failure::new(
                "console.decisions_unavailable",
                format!("the console cannot decide here: {why}"),
                "decide from a terminal with atomic gates or atomic parks where that works, or \
                 enroll with atomic gates enroll",
            ),
        )
    }

    /// A refusal the decision or release path gave, with the status it
    /// warrants.
    fn decided(e: anyhow::Error) -> Self {
        use atomic_durable::gate::DecideError;
        use atomic_durable::release::ReleaseError;
        if let Some(refused) = e.downcast_ref::<crate::parks::Refused>() {
            let status = match refused {
                crate::parks::Refused::NoSuchPark(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::BAD_REQUEST,
            };
            return Self::Command(status, e);
        }
        let status = match (
            e.downcast_ref::<DecideError>(),
            e.downcast_ref::<ReleaseError>(),
        ) {
            (Some(DecideError::NoSuchGate(_)), _) | (_, Some(ReleaseError::NoSuchPark(_))) => {
                StatusCode::NOT_FOUND
            }
            (
                Some(
                    DecideError::NotEnrolled(_)
                    | DecideError::BadCredential(_)
                    | DecideError::NotAnApprover { .. },
                ),
                _,
            )
            | (_, Some(ReleaseError::NotEnrolled(_) | ReleaseError::BadCredential(_))) => {
                StatusCode::FORBIDDEN
            }
            (
                Some(
                    DecideError::Conflict { .. }
                    | DecideError::ProposalChanged { .. }
                    | DecideError::CommandReused(_),
                ),
                _,
            )
            | (
                _,
                Some(
                    ReleaseError::AlreadyReleased { .. }
                    | ReleaseError::RunFinished { .. }
                    | ReleaseError::CommandReused(_),
                ),
            ) => StatusCode::CONFLICT,
            (Some(DecideError::BadAnswer { .. }), _)
            | (
                _,
                Some(ReleaseError::NoSuchAllowance(_) | ReleaseError::NotTheRunsAllowance { .. }),
            ) => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::Command(status, e)
    }
}

impl Api {
    /// What `POST path` with `body` does: decide a gate, answer a question
    /// or release a park, as the local operator, through the one path
    /// `atomic gates` and `atomic parks release` take; or why not.
    pub async fn decide(&self, target: Target, body: &[u8]) -> Result<Value, Refused> {
        let Target { id, action } = target;
        let verdict = match action {
            Action::Approve | Action::Answer => Some(Verdict::Approve),
            Action::Reject => Some(Verdict::Reject),
            Action::Release => None,
        };
        // Before anything is read: where no decision can be made, none is
        // tried.
        decisions(&self.state).map_err(Refused::unavailable)?;
        let rt = self.store().await?;
        let Some(verdict) = verdict else {
            let asked: ReleasingPark = serde_json::from_slice(body)
                .map_err(|e| Refused::bad(format!("the release cannot be read: {e}")))?;
            let (release, command_id) = crate::parks::release_as_operator(
                &rt,
                &self.state,
                crate::parks::Releasing {
                    park: id.clone(),
                    scope: asked.scope,
                    tokens: asked.tokens,
                    minutes: asked.minutes,
                    cost_usd: asked.cost_usd,
                    comment: asked.comment,
                    command_id: Some(asked.command_id),
                },
            )
            .await
            .map_err(Refused::decided)?;
            atomic_core::redact::Line::new()
                .plain("atomic: the console's operator released park ")
                .shown(&release.released.park.id)
                .plain(" by ")
                .shown(release.released.by.as_str())
                .plain(" (")
                .shown(&command_id)
                .plain(")")
                .log();
            return Ok(json!({
                "released": release.released,
                "command_id": command_id,
                "raised_nothing": release.raised_nothing,
            }));
        };
        let asked: Deciding = serde_json::from_slice(body)
            .map_err(|e| Refused::bad(format!("the decision cannot be read: {e}")))?;
        // An answer comes with an answer, and only then.
        let answering = action == Action::Answer;
        if answering != asked.answer.is_some() {
            return Err(Refused::bad(if answering {
                "an answer needs `answer`"
            } else {
                "only an answer takes `answer`"
            }));
        }
        let Some(found) = atomic_durable::gate::find(&*rt, &id)
            .await
            .map_err(anyhow::Error::from)?
        else {
            return Err(Refused::decided(
                atomic_durable::gate::DecideError::NoSuchGate(id).into(),
            ));
        };
        let decision = crate::gates::decide_as_operator(
            &rt,
            &self.state,
            &found,
            verdict,
            asked.comment,
            asked.answer,
            Some(asked.proposal),
            Some(asked.command_id),
        )
        .await
        .map_err(Refused::decided)?;
        atomic_core::redact::Line::new()
            .plain("atomic: the console's operator decided gate ")
            .shown(&found.id)
            .plain(": ")
            .shown(&format!("{:?}", decision.verdict).to_lowercase())
            .plain(" by ")
            .shown(decision.by.as_str())
            .plain(" (")
            .shown(&decision.command)
            .plain(")")
            .log();
        Ok(json!({ "decided": decision }))
    }
}

/// The entity tag of a response body.
fn tag(body: &str) -> String {
    let digest = Sha256::digest(body.as_bytes());
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("\"{hex}\"")
}

/// Whether `If-None-Match` names `etag`, or any (`*`).
fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim())
        .any(|t| t == "*" || t.strip_prefix("W/").unwrap_or(t) == etag)
}

/// `value` with status 200 and its `ETag`, or 304 and no body when the
/// request already has it.
pub fn polled(headers: &HeaderMap, value: &Value) -> Response {
    let body = value.to_string();
    let etag = tag(&body);
    if not_modified(headers, &etag) {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json".to_owned()),
            (header::ETAG, etag),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_segment_is_decoded_or_refused() {
        assert_eq!(decoded("bd-1.2_x").as_deref(), Some("bd-1.2_x"));
        assert_eq!(decoded("a%2Fb%20c").as_deref(), Some("a/b c"));
        for refused in ["%", "%2", "%zz", "%ff", "%c3"] {
            assert_eq!(decoded(refused), None, "{refused}");
        }
    }

    #[test]
    fn a_parameter_is_one_the_endpoint_takes_given_once() {
        let given = parameters(Some("q=a+b&limit=3"), &["q", "limit"]).expect("read");
        assert_eq!(given["q"], "a b");
        assert_eq!(number(&given, "limit", 20).expect("a number"), 3);
        assert!(matches!(
            parameters(Some("q=a&q=b"), &["q"]),
            Err(Refused::Request(StatusCode::BAD_REQUEST, _))
        ));
        assert!(matches!(
            parameters(Some("other=1"), &["q"]),
            Err(Refused::Request(StatusCode::BAD_REQUEST, _))
        ));
        assert!(parameters(None, &[]).expect("none").is_empty());
    }

    #[test]
    fn an_answer_the_page_has_is_not_sent_again() {
        let value = serde_json::json!({"a": 1});
        let first = polled(&HeaderMap::new(), &value);
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first.headers()[header::ETAG]
            .to_str()
            .expect("a tag")
            .to_owned();
        let mut asked = HeaderMap::new();
        asked.insert(header::IF_NONE_MATCH, etag.parse().expect("a header"));
        assert_eq!(polled(&asked, &value).status(), StatusCode::NOT_MODIFIED);
        asked.insert(
            header::IF_NONE_MATCH,
            format!("W/{etag}").parse().expect("a header"),
        );
        assert_eq!(polled(&asked, &value).status(), StatusCode::NOT_MODIFIED);
        asked.insert(
            header::IF_NONE_MATCH,
            "\"other\"".parse().expect("a header"),
        );
        assert_eq!(polled(&asked, &value).status(), StatusCode::OK);
        let changed = polled(&asked, &serde_json::json!({"a": 2}));
        assert_ne!(
            changed.headers()[header::ETAG],
            etag.as_str(),
            "a new answer, a new tag"
        );
    }
}
