// SPDX-License-Identifier: Apache-2.0

//! The `atomic` MCP server: the model-safe tools atomic offers an atom's
//! thread, served over MCP so that a stock Codex client can call them too,
//! through `mcpServer/tool/call`, with no change to Codex's protocol.
//!
//! One server runs for each hosted app-server, on loopback, speaking MCP's
//! Streamable HTTP with rmcp at Codex's pinned revision, as Codex's own
//! message board does. Each thread given atomic tools is bound to it by a
//! bearer token of its own, drawn when the thread starts and forgotten when
//! it stops, which the thread's configuration names as its `atomic` MCP
//! server. The token is the caller's identity: a call is served with the
//! tools of the thread its token was drawn for, and nothing in a request,
//! its arguments or its metadata chooses another. A request with no token,
//! or one the server does not know, is refused before MCP sees it, and an
//! MCP session serves only the token that opened it. Codex's client cannot
//! be told to skip proxies, so a turn whose request to the server a proxy
//! would carry is refused before the thread starts (see
//! [`proxied`]).
//!
//! The server lists only tools in [`MODEL_SAFE_TOOLS`]: graph reads and
//! graph proposals, whose writes land in the attempt's private candidate
//! batch and are never committed by the call, and the workflow tools, whose
//! starts are recorded with the attempt and made only once its step is
//! accepted. A thread whose tools offer any
//! other name does not start. Gate decisions, run control, taking an atom
//! over and settling an `outcome_unknown` effect are human-only actions; they
//! belong to a separate `atomic-admin` server behind a human credential, and
//! no name of theirs is in the list. Every call's arguments are validated
//! against the tool's full JSON Schema here, before the tool's host sees
//! them, and again by the host.

use super::{NativeToolHost, NativeToolSpec};
use anyhow::Context;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::StreamableHttpServerConfig;
use rmcp::transport::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::SessionManager;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The server's name, as a thread's configuration lists it and as
/// `mcpServer/tool/call` names it.
pub(super) const SERVER_NAME: &str = "atomic";

/// Every tool the `atomic` server may list: model-safe reads and proposals
/// only. A tool host that offers any other name is refused when its thread
/// starts, so no admin action can be listed here by mistake.
pub const MODEL_SAFE_TOOLS: &[&str] = &[
    "graph_ready",
    "graph_show",
    "graph_create",
    "graph_close",
    "graph_dep_add",
    "graph_remember",
    "workflow_start",
    "workflow_status",
];

/// The largest tool argument accepted, serialized.
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

/// The largest request body the server reads.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// The most connections the server holds open at once; one more is closed
/// as soon as it is accepted.
const MAX_CONNECTIONS: usize = 128;

/// How long a connection has to send a request's headers.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// The hosts a request may name: this machine's, by name or address.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// The MCP session header.
const SESSION: &str = "mcp-session-id";

/// Why a call is refused when its token names no thread.
const UNKNOWN_CALLER: &str = "atomic does not know this caller";

/// One tool a thread is given, with its argument schema compiled.
struct BoundTool {
    spec: NativeToolSpec,
    validator: jsonschema::Validator,
    listed: Tool,
}

/// The tools one thread is given, and their host.
struct Bound {
    host: Arc<dyn NativeToolHost>,
    tools: Vec<BoundTool>,
}

/// A token's SHA-256: a lookup compares digests, never the token itself.
type TokenDigest = [u8; 32];

/// The bound threads, by their token's digest, and each open MCP session,
/// by its id, with the digest of the token that opened it.
#[derive(Default)]
struct Callers {
    bound: HashMap<TokenDigest, Arc<Bound>>,
    sessions: HashMap<String, TokenDigest>,
}

type Shared = Arc<Mutex<Callers>>;

/// What the gate in front of MCP holds: the callers, and the sessions it
/// closes when their caller is gone.
#[derive(Clone)]
struct Gate {
    callers: Shared,
    sessions: Arc<LocalSessionManager>,
}

/// One running `atomic` server, for one hosted app-server, on the runtime
/// that started it.
pub(super) struct AtomicMcp {
    url: String,
    callers: Shared,
    sessions: Arc<LocalSessionManager>,
    cancellation: CancellationToken,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for AtomicMcp {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl AtomicMcp {
    /// Start a server on a loopback port of its own, on the current runtime.
    pub(super) async fn start() -> anyhow::Result<Arc<Self>> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .context("listen for atomic's MCP server")?;
        let url = format!(
            "http://{}/mcp",
            listener
                .local_addr()
                .context("read the MCP server's address")?
        );
        let callers: Shared = Arc::default();
        let sessions = Arc::new(LocalSessionManager::default());
        let cancellation = CancellationToken::new();
        // No request from a browser page, which carries an `Origin`, and none
        // that names a host other than this machine.
        let config = StreamableHttpServerConfig::default()
            .with_cancellation_token(cancellation.child_token())
            .with_max_request_body_bytes(MAX_REQUEST_BYTES)
            // `scripts/controls/atomic-mcp-hosts.row` switches this off.
            .with_allowed_hosts(LOOPBACK_HOSTS)
            // `scripts/controls/atomic-mcp-origin.row` switches this off.
            .enforce_origin_validation();
        let handler = Handler(Arc::clone(&callers));
        let service =
            StreamableHttpService::new(move || Ok(handler.clone()), Arc::clone(&sessions), config);
        let gate = Gate {
            callers: Arc::clone(&callers),
            sessions: Arc::clone(&sessions),
        };
        let app = axum::Router::new()
            .nest_service("/mcp", service)
            .layer(axum::middleware::from_fn_with_state(gate, admit));
        let serving = tokio::spawn(serve(listener, app, cancellation.clone()));
        Ok(Arc::new(Self {
            url,
            callers,
            sessions,
            cancellation,
            serving,
        }))
    }

    /// Stop the server, as its runtime's end does.
    #[cfg(test)]
    pub(super) fn stop(&self) {
        self.cancellation.cancel();
    }

    /// Whether the server has stopped, as it does with its runtime.
    pub(super) fn is_finished(&self) -> bool {
        self.serving.is_finished()
    }

    /// Bind a thread to `host`'s tools, under a fresh token. Fails, and
    /// binds nothing, when the host offers a tool that is not model-safe,
    /// one twice, or one whose schema does not compile or is not an object.
    pub(super) fn bind(self: &Arc<Self>, host: Arc<dyn NativeToolHost>) -> anyhow::Result<Binding> {
        let mut tools: Vec<BoundTool> = Vec::new();
        let mut names: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for spec in host.specs() {
            // `scripts/controls/atomic-mcp-model-safe.row` switches this off.
            anyhow::ensure!(
                MODEL_SAFE_TOOLS.contains(&spec.name),
                "`{}` is not a model-safe atomic tool",
                spec.name
            );
            anyhow::ensure!(
                // `scripts/controls/atomic-mcp-duplicate.row` switches this off.
                names.insert(spec.name),
                "duplicate atomic tool `{}`",
                spec.name
            );
            let validator = jsonschema::validator_for(&spec.parameters)
                .map_err(|e| anyhow::anyhow!("compile the `{}` tool's schema: {e}", spec.name))?;
            // `scripts/controls/atomic-mcp-schema-object.row` switches this off.
            let Value::Object(schema) = spec.parameters.clone() else {
                anyhow::bail!("the `{}` tool's schema is not an object", spec.name);
            };
            let listed = Tool::new(spec.name, spec.description, Arc::new(schema));
            tools.push(BoundTool {
                spec,
                validator,
                listed,
            });
        }
        let token = token()?;
        let digest = digest(&token);
        self.callers
            .lock()
            .expect("atomic MCP callers")
            .bound
            .insert(digest, Arc::new(Bound { host, tools }));
        Ok(Binding {
            server: Arc::clone(self),
            token,
            digest,
        })
    }
}

/// Serve `app` on `listener` until `cancellation`: at most
/// [`MAX_CONNECTIONS`] connections at once, each serving one request and
/// given [`HEADER_READ_TIMEOUT`] to send its headers.
async fn serve(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    cancellation: CancellationToken,
) {
    let open = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        let accepted = tokio::select! {
            () = cancellation.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            // A connection that failed before it was accepted, or a lack
            // of descriptors: wait a little rather than spin.
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // `scripts/controls/atomic-mcp-connections.row` switches this off.
        let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let service = hyper_util::service::TowerToHyperService::new(app.clone());
        let cancellation = cancellation.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut connection = hyper::server::conn::http1::Builder::new();
            connection.timer(hyper_util::rt::TokioTimer::new());
            // One request a connection: the deadline below runs whenever a
            // connection waits for headers, so a kept-alive one would be
            // closed under a client that meant to use it again.
            connection.keep_alive(false);
            // `scripts/controls/atomic-mcp-header-timeout.row` switches this off.
            connection.header_read_timeout(HEADER_READ_TIMEOUT);
            let served = connection.serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            tokio::select! {
                _ = served => {}
                () = cancellation.cancelled() => {}
            }
        });
    }
}

/// One thread's binding to the server. Dropping it forgets the token and
/// closes the sessions it opened: a call that presents either afterwards is
/// refused.
pub(super) struct Binding {
    server: Arc<AtomicMcp>,
    token: String,
    digest: TokenDigest,
}

impl Drop for Binding {
    fn drop(&mut self) {
        let closed: Vec<String> = {
            let mut callers = self.server.callers.lock().expect("atomic MCP callers");
            // `scripts/controls/atomic-mcp-forget.row` switches this off.
            callers.bound.remove(&self.digest);
            let digest = self.digest;
            let opened: Vec<String> = callers
                .sessions
                .iter()
                .filter(|(_, by)| **by == digest)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &opened {
                callers.sessions.remove(id);
            }
            opened
        };
        close_sessions(&self.server.sessions, closed);
    }
}

/// Close the MCP sessions `ids`, on the current runtime if there is one; a
/// session left open is unreachable anyway, since no caller owns it.
fn close_sessions(sessions: &Arc<LocalSessionManager>, ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let sessions = Arc::clone(sessions);
    handle.spawn(async move {
        for id in ids {
            let _ = sessions.close_session(&Arc::<str>::from(id)).await;
        }
    });
}

impl Binding {
    /// The `atomic` server as the thread's configuration names it: its
    /// address and the thread's token, required to start, with its tools
    /// approved, since none of them commits anything.
    pub(super) fn server_config(&self) -> codex_config::McpServerConfig {
        codex_config::McpServerConfig {
            transport: codex_config::McpServerTransportConfig::StreamableHttp {
                url: self.server.url.clone(),
                bearer_token_env_var: None,
                http_headers: Some(HashMap::from([(
                    AUTHORIZATION.as_str().to_owned(),
                    format!("Bearer {}", self.token),
                )])),
                env_http_headers: None,
                http_headers_helper: None,
            },
            auth: Default::default(),
            environment_id: codex_config::DEFAULT_MCP_SERVER_ENVIRONMENT_ID.into(),
            enabled: true,
            required: true,
            startup_readiness: Default::default(),
            supports_parallel_tool_calls: false,
            tool_input_schema_max_bytes: None,
            omit_tools_from: None,
            disabled_reason: None,
            startup_timeout_sec: None,
            tool_timeout_sec: None,
            default_tools_approval_mode: Some(codex_config::AppToolApproval::Approve),
            enabled_tools: None,
            disabled_tools: None,
            scopes: None,
            oauth: None,
            oauth_resource: None,
            tools: HashMap::new(),
        }
    }

    /// The server's address.
    pub(super) fn url(&self) -> &str {
        &self.server.url
    }

    /// The thread's token.
    #[cfg(test)]
    pub(super) fn token(&self) -> &str {
        &self.token
    }
}

/// Why the thread's requests to the `atomic` server at `url`, which carry
/// its token, would go to a proxy in cleartext, if they would. Codex's MCP
/// client is reqwest's with its own proxy rules, whatever Codex's
/// `respect_system_proxy` says, and cannot be told to skip proxies: those
/// rules are hyper-util's system matcher, the one asked here, which reads
/// the proxy variables and, on macOS and Windows, the system's proxy
/// settings (not their bypass lists), with `NO_PROXY` exempting a host
/// from either.
pub(super) fn proxied(url: &str) -> Option<String> {
    let Ok(uri) = url.parse::<axum::http::Uri>() else {
        return Some(format!("atomic's MCP server address {url} does not parse"));
    };
    let matcher = hyper_util::client::proxy::matcher::Matcher::from_system();
    // `scripts/controls/atomic-mcp-proxy.row` switches this off.
    let proxied = matcher.intercept(&uri).is_some();
    proxied.then(|| {
        format!(
            "atomic's MCP server {url} is plain http on this machine, and the proxy settings \
             Codex's client follows (the proxy variables, or on macOS and Windows the system's) \
             would send the thread's MCP token there through a proxy in cleartext; set NO_PROXY \
             to include 127.0.0.1"
        )
    })
}

/// Tools for a thread given none, for `scripts/controls/` rows that give
/// every thread the `atomic` server.
#[cfg(test)]
#[allow(dead_code)] // Named only by that row's switched-off source.
pub(super) fn every_thread_tools() -> Option<Arc<dyn NativeToolHost>> {
    Some(tests::Counted::named("graph_ready"))
}

/// A fresh, unguessable token.
fn token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("draw an MCP token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn digest(token: &str) -> TokenDigest {
    Sha256::digest(token.as_bytes()).into()
}

/// Let in only a request whose bearer token names a bound thread, and that
/// names no session but one its own token opened; and note which token
/// opened each new session.
async fn admit(
    axum::extract::State(gate): axum::extract::State<Gate>,
    request: Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    // `scripts/controls/atomic-mcp-caller.row` switches this off.
    let Some(digest) = caller(&gate.callers, request.headers()) else {
        return Err(StatusCode::UNAUTHORIZED);
    };
    let session = request.headers().get(SESSION).cloned();
    if let Some(session) = &session {
        let id = session.to_str().map_err(|_| StatusCode::NOT_FOUND)?;
        let callers = gate.callers.lock().expect("atomic MCP callers");
        // `scripts/controls/atomic-mcp-session-owner.row` switches this off.
        if callers.sessions.get(id) != Some(&digest) {
            return Err(StatusCode::NOT_FOUND);
        }
    }
    let response = next.run(request).await;
    if session.is_none()
        && let Some(id) = response.headers().get(SESSION)
        && let Ok(id) = id.to_str()
    {
        let mut callers = gate.callers.lock().expect("atomic MCP callers");
        if callers.bound.contains_key(&digest) {
            callers.sessions.insert(id.to_owned(), digest);
        } else {
            // Its thread stopped while the session opened.
            drop(callers);
            close_sessions(&gate.sessions, vec![id.to_owned()]);
        }
    }
    Ok(response)
}

/// The digest of a request's bearer token, if it has one.
fn token_digest(headers: &axum::http::HeaderMap) -> Option<TokenDigest> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    Some(digest(token))
}

/// The digest of a request's bearer token, if it names a bound thread.
fn caller(callers: &Shared, headers: &axum::http::HeaderMap) -> Option<TokenDigest> {
    let digest = token_digest(headers)?;
    let callers = callers.lock().expect("atomic MCP callers");
    callers.bound.contains_key(&digest).then_some(digest)
}

/// The thread a request's bearer token was drawn for, if any.
fn bound_of(callers: &Shared, headers: &axum::http::HeaderMap) -> Option<Arc<Bound>> {
    let digest = token_digest(headers)?;
    let callers = callers.lock().expect("atomic MCP callers");
    callers.bound.get(&digest).cloned()
}

/// The MCP side of the server: every request is served for the thread its
/// own token names, looked up again for each request.
#[derive(Clone)]
struct Handler(Shared);

impl Handler {
    fn bound(&self, context: &RequestContext<RoleServer>) -> Result<Arc<Bound>, ErrorData> {
        // The HTTP request this MCP request came in, whose own token names
        // its caller.
        let request = context.extensions.get::<axum::http::request::Parts>();
        let bound = match request {
            // `scripts/controls/atomic-mcp-own-caller.row` switches this off.
            Some(parts) => bound_of(&self.0, &parts.headers),
            // `scripts/controls/atomic-mcp-no-request.row` switches this off.
            None => None,
        };
        bound.ok_or_else(|| ErrorData::invalid_request(UNKNOWN_CALLER, None))
    }
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let bound = self.bound(&context)?;
        if request.is_some_and(|r| r.cursor.is_some()) {
            return Err(ErrorData::invalid_params(
                "atomic's tools are listed in one page",
                None,
            ));
        }
        Ok(ListToolsResult::with_all_items(
            bound.tools.iter().map(|t| t.listed.clone()).collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let bound = self.bound(&context)?;
        let Some(tool) = bound.tools.iter().find(|t| t.spec.name == request.name) else {
            return Err(ErrorData::invalid_params(
                format!(
                    "`{}` is not one of this thread's atomic tools",
                    request.name
                ),
                None,
            ));
        };
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        Ok(call(&bound, tool, arguments, &context.ct).await.into())
    }
}

/// Why a call ends when its caller cancels it.
const CANCELLED: &str = "the call was cancelled before it finished";

/// Run one call: its arguments are bounded and checked against the tool's
/// full schema before its host sees them, and a call whose caller sends
/// MCP's cancellation notice for it is dropped where it stands once the
/// notice arrives, so it does no more after that. A caller that stops
/// waiting without the notice leaves its call to finish.
async fn call(
    bound: &Bound,
    tool: &BoundTool,
    arguments: Value,
    cancelled: &CancellationToken,
) -> CallToolResult {
    let refused = |why: String| CallToolResult::error(vec![ContentBlock::text(why)]);
    match serde_json::to_vec(&arguments) {
        // `scripts/controls/atomic-mcp-argument-size.row` switches this off.
        Ok(bytes) if bytes.len() <= MAX_ARGUMENT_BYTES => {}
        Ok(_) => return refused(format!("tool argument exceeds {MAX_ARGUMENT_BYTES} bytes")),
        Err(e) => return refused(format!("invalid tool argument: {e}")),
    }
    // `scripts/controls/atomic-mcp-schema.row` switches this off.
    if let Err(e) = tool.validator.validate(&arguments) {
        return refused(format!(
            "invalid tool argument at `{}`: {e}",
            e.instance_path()
        ));
    }
    let ran = bound.host.call(tool.spec.name, arguments);
    // `scripts/controls/atomic-mcp-cancel.row` switches this off.
    let ran = tokio::select! { biased; () = cancelled.cancelled() => None, ran = ran => Some(ran) };
    match ran {
        None => refused(CANCELLED.to_owned()),
        Some(Ok(value @ Value::Object(_))) => CallToolResult::structured(value),
        Some(Ok(value)) => CallToolResult::success(vec![ContentBlock::text(value.to_string())]),
        Some(Err(why)) => refused(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Human-only actions: what the `atomic-admin` server holds (see
    /// [`crate::admin::TOOLS`]), and what it will.
    const ADMIN_ACTIONS: &[&str] = &[
        "gates_list",
        "gate_approve",
        "gate_reject",
        "gate_decide",
        "run_cancel",
        "run_retry",
        "run_fork",
        "run_pause",
        "atom_take_over",
        "outcome_settle",
        "effect_resend",
        "policy_set",
        "trust_raise",
    ];

    type Called<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

    fn spec(name: &'static str, parameters: Value) -> NativeToolSpec {
        NativeToolSpec {
            name,
            description: "A test tool.",
            parameters,
        }
    }

    fn limit_schema() -> Value {
        json!({"type":"object","additionalProperties":false,"required":["limit"],
            "properties":{"limit":{"type":"integer","minimum":1,"maximum":100}}})
    }

    /// A host with one tool of a given name, counting its calls.
    #[derive(Debug)]
    pub(super) struct Counted {
        name: &'static str,
        calls: AtomicUsize,
    }

    impl Counted {
        pub(super) fn named(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl NativeToolHost for Counted {
        fn specs(&self) -> Vec<NativeToolSpec> {
            vec![spec(self.name, limit_schema())]
        }

        fn call<'a>(&'a self, _name: &'a str, arguments: Value) -> Called<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(json!({ "seen": arguments }))))
        }
    }

    /// A host offering exactly `0`'s tools, never called.
    #[derive(Debug)]
    struct Listing(Vec<NativeToolSpec>);

    impl NativeToolHost for Listing {
        fn specs(&self) -> Vec<NativeToolSpec> {
            self.0.clone()
        }

        fn call<'a>(&'a self, _name: &'a str, _arguments: Value) -> Called<'a> {
            Box::pin(std::future::ready(Err("never called".to_owned())))
        }
    }

    /// A host whose one call never finishes, counting the calls begun and
    /// those dropped.
    #[derive(Debug, Default)]
    struct Stalled {
        begun: AtomicUsize,
        dropped: Arc<AtomicUsize>,
    }

    struct Dropped(Arc<AtomicUsize>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl NativeToolHost for Stalled {
        fn specs(&self) -> Vec<NativeToolSpec> {
            vec![spec("graph_create", json!({"type":"object"}))]
        }

        fn call<'a>(&'a self, _name: &'a str, _arguments: Value) -> Called<'a> {
            self.begun.fetch_add(1, Ordering::SeqCst);
            let dropped = Dropped(Arc::clone(&self.dropped));
            Box::pin(async move {
                let _dropped = dropped;
                std::future::pending::<()>().await;
                Ok(json!({"landed": true}))
            })
        }
    }

    /// One JSON-RPC message over HTTP, with `token` as its bearer and
    /// `headers` besides, when there are any.
    async fn post_with(
        url: &str,
        token: Option<&str>,
        session: Option<&str>,
        headers: &[(&str, &str)],
        body: Value,
    ) -> (u16, Option<String>, String) {
        let mut request = reqwest::Client::new()
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-06-18")
            .body(body.to_string());
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(session) = session {
            request = request.header(SESSION, session);
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.send().await.expect("a reply");
        let status = response.status().as_u16();
        let session = response
            .headers()
            .get(SESSION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (status, session, response.text().await.expect("a body"))
    }

    async fn post(
        url: &str,
        token: Option<&str>,
        session: Option<&str>,
        body: Value,
    ) -> (u16, Option<String>, String) {
        post_with(url, token, session, &[], body).await
    }

    /// The one JSON-RPC message of a reply, sent as JSON or as one SSE event.
    fn message(body: &str) -> Value {
        let data = body
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(body);
        serde_json::from_str(data).unwrap_or_else(|e| panic!("{e}: {body}"))
    }

    fn initialize_body() -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}})
    }

    /// Open an MCP session as `token`, returning its id.
    async fn initialize(url: &str, token: &str) -> String {
        let (status, session, body) = post(url, Some(token), None, initialize_body()).await;
        assert_eq!(status, 200, "{body}");
        let session = session.expect("a session id");
        let (status, _, body) = post(
            url,
            Some(token),
            Some(&session),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        assert_eq!(status, 202, "{body}");
        session
    }

    async fn rpc(url: &str, token: &str, session: &str, method: &str, params: Value) -> Value {
        let (status, _, body) = post(
            url,
            Some(token),
            Some(session),
            json!({"jsonrpc":"2.0","id":2,"method":method,"params":params}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        message(&body)
    }

    /// reqwest's clients, Codex's MCP client among them, decide whether to
    /// use a proxy with hyper-util's system matcher, the one [`proxied`]
    /// asks. The lock holds one hyper-util, which every reqwest uses, so the
    /// two answers cannot come from different versions.
    #[test]
    fn reqwest_and_atomic_ask_one_hyper_util() {
        let lock = include_str!("../../../../Cargo.lock");
        let named = |name: &str| {
            let line = format!("\nname = \"{name}\"\n");
            lock.split("[[package]]")
                .filter(|package| package.contains(&line))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            named("hyper-util").len(),
            1,
            "the lock holds two hyper-utils"
        );
        let reqwests = named("reqwest");
        assert!(!reqwests.is_empty(), "the lock holds no reqwest");
        for package in reqwests {
            assert!(
                package.contains(" \"hyper-util\",\n"),
                "a reqwest without hyper-util: {package}"
            );
        }
    }

    /// No admin action is a model-safe tool, and a host that offers one,
    /// or any name outside the list, binds nothing.
    #[test]
    fn no_admin_action_is_a_model_safe_tool() {
        for admin in ADMIN_ACTIONS {
            assert!(!MODEL_SAFE_TOOLS.contains(admin), "{admin} is listed");
        }
        #[cfg(target_os = "linux")]
        for tool in crate::admin::TOOLS {
            assert!(
                ADMIN_ACTIONS.contains(&tool.name),
                "atomic-admin's {} is not checked here",
                tool.name
            );
        }
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            for name in [
                "gate_approve",
                "gate_reject",
                "gates_list",
                "graph_claim",
                "graph_ping",
            ] {
                let refused = server.bind(Counted::named(name)).err().expect("a refusal");
                assert_eq!(
                    refused.to_string(),
                    format!("`{name}` is not a model-safe atomic tool")
                );
            }
            assert!(server.callers.lock().expect("callers").bound.is_empty());
        });
    }

    /// A host that offers one tool twice, or a tool whose schema is valid
    /// JSON Schema but not an object, which MCP needs, binds nothing.
    #[test]
    fn a_tool_offered_twice_or_with_no_object_schema_binds_nothing() {
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let twice = Listing(vec![
                spec("graph_ready", limit_schema()),
                spec("graph_ready", limit_schema()),
            ]);
            let refused = server.bind(Arc::new(twice)).err().expect("a refusal");
            assert_eq!(refused.to_string(), "duplicate atomic tool `graph_ready`");
            let boolean = Listing(vec![spec("graph_ready", json!(true))]);
            let refused = server.bind(Arc::new(boolean)).err().expect("a refusal");
            assert_eq!(
                refused.to_string(),
                "the `graph_ready` tool's schema is not an object"
            );
            assert!(server.callers.lock().expect("callers").bound.is_empty());
        });
    }

    /// A thread's token lists its own tools and calls them, on a session it
    /// opened; a request with no token, a stranger's, a forgotten one, one
    /// on another token's session, from a browser page or naming another
    /// host is refused before MCP sees it, and a forgotten token's sessions
    /// are closed.
    #[test]
    fn a_token_reaches_only_its_own_threads_tools() {
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let ready = Counted::named("graph_ready");
            let show = Counted::named("graph_show");
            let a = server.bind(ready.clone()).expect("bind a");
            let b = server.bind(show.clone()).expect("bind b");
            let url = a.url().to_owned();

            let session = initialize(&url, a.token()).await;
            let listed = rpc(&url, a.token(), &session, "tools/list", json!({})).await;
            let names: Vec<&str> = listed["result"]["tools"]
                .as_array()
                .expect("tools")
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect();
            assert_eq!(names, vec!["graph_ready"]);
            // The other thread's tool, asked for by name, is not this one's.
            let other = rpc(
                &url,
                a.token(),
                &session,
                "tools/call",
                json!({"name":"graph_show","arguments":{"limit":1}}),
            )
            .await;
            assert_eq!(
                other["error"]["message"],
                "`graph_show` is not one of this thread's atomic tools"
            );
            assert_eq!(show.calls.load(Ordering::SeqCst), 0);
            // b's own session lists b's tool; b's token on a's session, and
            // a's on b's, are refused.
            let b_session = initialize(&url, b.token()).await;
            let as_b = rpc(&url, b.token(), &b_session, "tools/list", json!({})).await;
            assert_eq!(as_b["result"]["tools"][0]["name"], "graph_show");
            let list = json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}});
            for (token, on) in [(b.token(), &session), (a.token(), &b_session)] {
                let (status, _, body) = post(&url, Some(token), Some(on), list.clone()).await;
                assert_eq!(status, 404, "another token's session served: {body}");
            }

            for token in [None, Some("not-a-token")] {
                let (status, _, _) = post(&url, token, None, initialize_body()).await;
                assert_eq!(status, 401, "{token:?} was let in");
            }
            let basic = format!("Basic {}", a.token());
            let (status, _, _) = post_with(
                &url,
                None,
                None,
                &[("authorization", &basic)],
                initialize_body(),
            )
            .await;
            assert_eq!(status, 401, "a token in another scheme was let in");
            let (status, _, body) = post_with(
                &url,
                Some(a.token()),
                None,
                &[("origin", "http://127.0.0.1")],
                initialize_body(),
            )
            .await;
            assert_eq!(status, 403, "a browser page's request was let in: {body}");
            let (status, _, body) = post_with(
                &url,
                Some(a.token()),
                None,
                &[("host", "atomic.example")],
                initialize_body(),
            )
            .await;
            assert_eq!(
                status, 403,
                "a request naming another host was let in: {body}"
            );

            let forgotten = b.token().to_owned();
            drop(b);
            let (status, _, _) = post(&url, Some(&forgotten), None, initialize_body()).await;
            assert_eq!(status, 401, "a stopped thread's token was let in");
            assert!(
                !server
                    .callers
                    .lock()
                    .expect("callers")
                    .sessions
                    .contains_key(&b_session),
                "a stopped thread's session is still its"
            );
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while server
                .sessions
                .sessions
                .read()
                .await
                .contains_key(b_session.as_str())
            {
                assert!(
                    std::time::Instant::now() < until,
                    "a stopped thread's session stayed open"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            drop(a);
        });
    }

    /// An argument the tool's schema refuses, or one too large, never
    /// reaches its host.
    #[test]
    fn arguments_are_checked_against_the_full_schema() {
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let ready = Counted::named("graph_ready");
            let a = server.bind(ready.clone()).expect("bind");
            let url = a.url().to_owned();
            let session = initialize(&url, a.token()).await;
            let call = |arguments: Value| {
                let (url, token, session) = (url.clone(), a.token().to_owned(), session.clone());
                async move {
                    rpc(
                        &url,
                        &token,
                        &session,
                        "tools/call",
                        json!({"name":"graph_ready","arguments":arguments}),
                    )
                    .await
                }
            };
            let reason = |refused: &Value| {
                assert_eq!(refused["result"]["isError"], true, "let through: {refused}");
                refused["result"]["content"][0]["text"]
                    .as_str()
                    .expect("a reason")
                    .to_owned()
            };
            for bad in [
                json!({"limit": 0}),
                json!({}),
                json!({"limit":1,"extra":true}),
            ] {
                let text = reason(&call(bad).await);
                assert!(text.starts_with("invalid tool argument at `"), "{text}");
            }
            let large = json!({"limit": 1, "pad": "x".repeat(MAX_ARGUMENT_BYTES)});
            assert_eq!(
                reason(&call(large).await),
                format!("tool argument exceeds {MAX_ARGUMENT_BYTES} bytes")
            );
            assert_eq!(ready.calls.load(Ordering::SeqCst), 0);
            let served = call(json!({"limit": 3})).await;
            assert_eq!(served["result"]["structuredContent"]["seen"]["limit"], 3);
            assert_eq!(ready.calls.load(Ordering::SeqCst), 1);
        });
    }

    /// A call whose caller sends MCP's cancellation notice for it is
    /// dropped where it stands once the notice arrives.
    #[test]
    fn a_cancelled_call_is_dropped_where_it_stands() {
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let stalled = Arc::new(Stalled::default());
            let a = server.bind(stalled.clone()).expect("bind");
            let url = a.url().to_owned();
            let session = initialize(&url, a.token()).await;
            let call = tokio::spawn({
                let (url, token, session) = (url.clone(), a.token().to_owned(), session.clone());
                async move {
                    rpc(
                        &url,
                        &token,
                        &session,
                        "tools/call",
                        json!({"name":"graph_create","arguments":{}}),
                    )
                    .await
                }
            });
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while stalled.begun.load(Ordering::SeqCst) == 0 {
                assert!(std::time::Instant::now() < until, "the call never began");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let (status, _, body) = post(
                &url,
                Some(a.token()),
                Some(&session),
                json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                       "params":{"requestId":2,"reason":"the caller stopped waiting"}}),
            )
            .await;
            assert_eq!(status, 202, "{body}");
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while stalled.dropped.load(Ordering::SeqCst) == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "the cancelled call ran on"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            call.abort();
        });
    }

    /// An MCP request that came in no HTTP request, so carries no token,
    /// is refused, whoever else is bound.
    #[test]
    fn a_request_with_no_http_request_is_refused() {
        use rmcp::ServiceExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let _a = server.bind(Counted::named("graph_ready")).expect("bind");
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            let handler = Handler(Arc::clone(&server.callers));
            let serving = tokio::spawn(async move {
                if let Ok(running) = handler.serve(tokio::io::split(theirs)).await {
                    let _ = running.waiting().await;
                }
            });
            let (read, mut write) = tokio::io::split(ours);
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut send = async |message: Value| {
                write
                    .write_all(format!("{message}\n").as_bytes())
                    .await
                    .expect("write");
            };
            send(initialize_body()).await;
            let initialized = lines.next_line().await.expect("read").expect("a reply");
            assert!(initialized.contains("\"result\""), "{initialized}");
            send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
            send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})).await;
            let listed: Value =
                serde_json::from_str(&lines.next_line().await.expect("read").expect("a reply"))
                    .expect("JSON");
            assert_eq!(listed["error"]["message"], UNKNOWN_CALLER, "{listed}");
            serving.abort();
        });
    }

    /// The server holds at most [`MAX_CONNECTIONS`] connections, closing
    /// the next as soon as it is accepted, and closes one that sends no
    /// headers within [`HEADER_READ_TIMEOUT`].
    #[test]
    fn connections_are_bounded_and_must_send_headers_in_time() {
        use tokio::io::AsyncReadExt;
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            let address = server
                .url
                .trim_start_matches("http://")
                .trim_end_matches("/mcp")
                .to_owned();
            let mut held = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                held.push(
                    tokio::net::TcpStream::connect(&address)
                        .await
                        .expect("a connection"),
                );
            }
            // Accepted in order: once the last held one is, the next is the
            // one over the bound.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let mut over = tokio::net::TcpStream::connect(&address)
                .await
                .expect("a connection");
            let mut byte = [0u8; 1];
            let closed = tokio::time::timeout(Duration::from_secs(5), over.read(&mut byte)).await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a connection over the bound was held: {closed:?}"
            );
            let first = held.first_mut().expect("a held connection");
            let closed = tokio::time::timeout(
                HEADER_READ_TIMEOUT + Duration::from_secs(5),
                first.read(&mut byte),
            )
            .await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a connection that sent no headers was held: {closed:?}"
            );
        });
    }
}
