// SPDX-License-Identifier: Apache-2.0

//! The console's read API, `/api/v0`: what the project's store holds, in the
//! same JSON as the matching `--json` command, each answer made by the code
//! that command prints.
//!
//! | Request | The same as |
//! | --- | --- |
//! | `GET /api/v0/runs/<run-id>` | `atomic runs show <run-id> --json`, its steps' times included |
//! | `GET /api/v0/gates[?all=true]` | `atomic gates list --json [--all]` |
//! | `GET /api/v0/parks` | `atomic parks list --json` |
//! | `GET /api/v0/graph/ready[?limit=N]` | `atomic graph ready --json [--limit N]` |
//! | `GET /api/v0/graph/items/<id>` | `atomic graph show <id> --json` |
//! | `GET /api/v0/graph/search?q=<phrase>[&status=S][&limit=N]` | `atomic graph search <phrase> --json [--status S] [--limit N]` |
//! | `GET /api/v0/goals` | `atomic goals list --json` |
//! | `GET /api/v0/goals/<name>` | `atomic goals show <name> --json` |
//! | `GET /api/v0/config` | `atomic config --json`, with the flags this process was started with |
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
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// What the API reads, for one project.
pub struct Api {
    state: ProjectState,
    engine: EngineArgs,
    /// The store, opened at the first request that needs it; one that cannot
    /// be opened is tried again at the next.
    store: Mutex<Option<Arc<Durare>>>,
}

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
            store: Mutex::new(None),
        }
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
            ["config"] => {
                none(query)?;
                let (engine, root) = (self.engine.clone(), self.state.root().to_owned());
                let doc = tokio::task::spawn_blocking(move || {
                    crate::settings::config_document(&engine, Some(&root))
                })
                .await
                .map_err(anyhow::Error::from)??;
                Ok(doc)
            }
            _ => Err(Refused::no_endpoint()),
        }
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
