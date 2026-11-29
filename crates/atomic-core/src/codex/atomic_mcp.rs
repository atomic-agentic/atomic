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
//! server. The token is the caller's identity: a
//! call is served with the tools of the thread its token was drawn for, and
//! nothing in a request, its arguments or its metadata chooses another. A
//! request with no token, or one the server does not know, is refused before
//! MCP sees it.
//!
//! The server lists only tools in [`MODEL_SAFE_TOOLS`]: graph reads and
//! graph proposals, whose writes land in the attempt's private candidate
//! batch and are never committed by the call. A thread whose tools offer any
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
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// The server's name, as a thread's configuration lists it and as
/// `mcpServer/tool/call` names it.
pub(super) const SERVER_NAME: &str = "atomic";

/// Every tool the `atomic` server may list: model-safe reads and proposals
/// only. A tool host that offers any other name is refused when its thread
/// starts, so no admin action can be listed here by mistake.
pub(super) const MODEL_SAFE_TOOLS: &[&str] = &[
    "graph_ready",
    "graph_show",
    "graph_create",
    "graph_close",
    "graph_dep_add",
    "graph_remember",
];

/// The most tools one thread is given.
const MAX_TOOLS: usize = 16;

/// The largest tool argument accepted, serialized.
const MAX_ARGUMENT_BYTES: usize = 16 * 1024;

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

/// Bound threads, by the SHA-256 of their token: a lookup compares digests,
/// never the token itself.
type Bindings = Arc<Mutex<HashMap<[u8; 32], Arc<Bound>>>>;

/// One running `atomic` server, for one hosted app-server.
pub(super) struct AtomicMcp {
    url: String,
    bindings: Bindings,
    cancellation: CancellationToken,
}

impl Drop for AtomicMcp {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl AtomicMcp {
    /// Start a server on a loopback port of its own.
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
        let bindings: Bindings = Arc::default();
        let cancellation = CancellationToken::new();
        // Loopback hosts only, which is rmcp's default, and no request from a
        // browser page: one that carries an `Origin` is refused.
        let config = StreamableHttpServerConfig::default()
            .with_cancellation_token(cancellation.child_token())
            .enforce_origin_validation();
        let handler = Handler(Arc::clone(&bindings));
        let service = StreamableHttpService::new(
            move || Ok(handler.clone()),
            Arc::new(LocalSessionManager::default()),
            config,
        );
        let app = axum::Router::new().nest_service("/mcp", service).layer(
            axum::middleware::from_fn_with_state(Arc::clone(&bindings), admit),
        );
        let shutdown = cancellation.clone();
        tokio::spawn(async move {
            let served = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
            if let Err(e) = served {
                crate::log_line!("atomic's MCP server stopped: {e}");
            }
        });
        Ok(Arc::new(Self {
            url,
            bindings,
            cancellation,
        }))
    }

    /// Bind a thread to `host`'s tools, under a fresh token. Fails, and
    /// binds nothing, when the host offers a tool that is not model-safe,
    /// too many tools, one twice, or one whose schema does not compile.
    pub(super) fn bind(self: &Arc<Self>, host: Arc<dyn NativeToolHost>) -> anyhow::Result<Binding> {
        let specs = host.specs();
        anyhow::ensure!(specs.len() <= MAX_TOOLS, "too many atomic tools");
        let mut tools = Vec::with_capacity(specs.len());
        for spec in specs {
            // `scripts/controls/atomic-mcp-model-safe.row` switches this off.
            anyhow::ensure!(
                MODEL_SAFE_TOOLS.contains(&spec.name),
                "`{}` is not a model-safe atomic tool",
                spec.name
            );
            anyhow::ensure!(
                tools.iter().all(|t: &BoundTool| t.spec.name != spec.name),
                "duplicate atomic tool `{}`",
                spec.name
            );
            let validator = jsonschema::validator_for(&spec.parameters)
                .map_err(|e| anyhow::anyhow!("compile the `{}` tool's schema: {e}", spec.name))?;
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
        self.bindings
            .lock()
            .expect("atomic MCP bindings")
            .insert(digest, Arc::new(Bound { host, tools }));
        Ok(Binding {
            server: Arc::clone(self),
            token,
            digest,
        })
    }
}

/// One thread's binding to the server. Dropping it forgets the token: a
/// call that presents it afterwards is refused.
pub(super) struct Binding {
    server: Arc<AtomicMcp>,
    token: String,
    digest: [u8; 32],
}

impl Drop for Binding {
    fn drop(&mut self) {
        // `scripts/controls/atomic-mcp-forget.row` switches this off.
        self.server
            .bindings
            .lock()
            .expect("atomic MCP bindings")
            .remove(&self.digest);
    }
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
    #[cfg(test)]
    pub(super) fn url(&self) -> &str {
        &self.server.url
    }

    /// The thread's token.
    #[cfg(test)]
    pub(super) fn token(&self) -> &str {
        &self.token
    }
}

/// A fresh, unguessable token.
fn token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("draw an MCP token: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Let in only a request whose bearer token names a bound thread.
async fn admit(
    axum::extract::State(bindings): axum::extract::State<Bindings>,
    request: Request,
    next: Next,
) -> Result<axum::response::Response, StatusCode> {
    // `scripts/controls/atomic-mcp-caller.row` switches this off.
    if caller(&bindings, request.headers()).is_none() {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(next.run(request).await)
}

/// The thread a request's bearer token was drawn for, if any.
fn caller(bindings: &Bindings, headers: &axum::http::HeaderMap) -> Option<Arc<Bound>> {
    let token = headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    bindings
        .lock()
        .expect("atomic MCP bindings")
        .get(&digest(token))
        .cloned()
}

/// The MCP side of the server: every request is served for the thread its
/// own token names, looked up again for each request.
#[derive(Clone)]
struct Handler(Bindings);

impl Handler {
    fn bound(&self, context: &RequestContext<RoleServer>) -> Result<Arc<Bound>, ErrorData> {
        // The HTTP request this MCP request came in, whose own token names
        // its caller.
        let request = context.extensions.get::<axum::http::request::Parts>();
        let bound = match request {
            // `scripts/controls/atomic-mcp-own-caller.row` switches this off.
            Some(parts) => caller(&self.0, &parts.headers),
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
        Ok(call(&bound, tool, arguments).await.into())
    }
}

/// Run one call: its arguments are bounded and checked against the tool's
/// full schema before its host sees them.
async fn call(bound: &Bound, tool: &BoundTool, arguments: Value) -> CallToolResult {
    let refused = |why: String| CallToolResult::error(vec![ContentBlock::text(why)]);
    match serde_json::to_vec(&arguments) {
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
    match bound.host.call(tool.spec.name, arguments).await {
        Ok(value @ Value::Object(_)) => CallToolResult::structured(value),
        Ok(value) => CallToolResult::success(vec![ContentBlock::text(value.to_string())]),
        Err(why) => refused(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// What the `atomic-admin` server will hold: human-only actions.
    const ADMIN_ACTIONS: &[&str] = &[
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

    /// A host with one tool of a given name, counting its calls.
    #[derive(Debug)]
    struct Counted {
        name: &'static str,
        calls: AtomicUsize,
    }

    impl Counted {
        fn named(name: &'static str) -> Arc<Self> {
            Arc::new(Self {
                name,
                calls: AtomicUsize::new(0),
            })
        }
    }

    impl NativeToolHost for Counted {
        fn specs(&self) -> Vec<NativeToolSpec> {
            vec![NativeToolSpec {
                name: self.name,
                description: "A test tool.",
                parameters: json!({"type":"object","additionalProperties":false,
                    "required":["limit"],
                    "properties":{"limit":{"type":"integer","minimum":1,"maximum":100}}}),
                external_context: true,
            }]
        }

        fn call<'a>(
            &'a self,
            _name: &'a str,
            arguments: Value,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(json!({ "seen": arguments }))))
        }
    }

    /// A raw MCP client over HTTP: one JSON-RPC request, with `token` as
    /// its bearer when there is one.
    async fn post(
        url: &str,
        token: Option<&str>,
        session: Option<&str>,
        body: Value,
    ) -> (u16, Option<String>, String) {
        let client = reqwest::Client::new();
        let mut request = client
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", "2025-06-18")
            .body(body.to_string());
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(session) = session {
            request = request.header("mcp-session-id", session);
        }
        let response = request.send().await.expect("a reply");
        let status = response.status().as_u16();
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (status, session, response.text().await.expect("a body"))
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

    /// Open an MCP session as `token`, returning its id.
    async fn initialize(url: &str, token: &str) -> String {
        let (status, session, body) = post(
            url,
            Some(token),
            None,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}}),
        )
        .await;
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

    /// No admin action is a model-safe tool, and a host that offers one,
    /// or any name outside the list, binds nothing.
    #[test]
    fn no_admin_action_is_a_model_safe_tool() {
        for admin in ADMIN_ACTIONS {
            assert!(!MODEL_SAFE_TOOLS.contains(admin), "{admin} is listed");
        }
        crate::testing::on_codex_runtime(async {
            let server = AtomicMcp::start().await.expect("server");
            for name in ["gate_approve", "graph_claim", "graph_ping"] {
                let refused = server.bind(Counted::named(name)).err().expect("a refusal");
                assert_eq!(
                    refused.to_string(),
                    format!("`{name}` is not a model-safe atomic tool")
                );
            }
            assert!(server.bindings.lock().expect("bindings").is_empty());
        });
    }

    /// A thread's token lists its own tools and calls them; a request with
    /// no token, a stranger's or a forgotten one is refused before MCP sees
    /// it.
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
            // b's token on a's session is served as b.
            let as_b = rpc(&url, b.token(), &session, "tools/list", json!({})).await;
            assert_eq!(as_b["result"]["tools"][0]["name"], "graph_show");

            let initialize_body = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}});
            for token in [None, Some("not-a-token")] {
                let (status, _, _) = post(&url, token, None, initialize_body.clone()).await;
                assert_eq!(status, 401, "{token:?} was let in");
            }
            // A token in another scheme, or a known token sent from a browser
            // page, is refused too.
            let status = |headers: Vec<(&'static str, String)>| {
                let (url, body) = (url.clone(), initialize_body.clone());
                async move {
                    let mut request = reqwest::Client::new()
                        .post(&url)
                        .header("accept", "application/json, text/event-stream")
                        .header("content-type", "application/json")
                        .body(body.to_string());
                    for (name, value) in headers {
                        request = request.header(name, value);
                    }
                    request.send().await.expect("a reply").status().as_u16()
                }
            };
            assert_eq!(
                status(vec![("authorization", format!("Basic {}", a.token()))]).await,
                401
            );
            let from_a_page = status(vec![
                ("authorization", format!("Bearer {}", a.token())),
                ("origin", "http://127.0.0.1".to_owned()),
            ])
            .await;
            assert_eq!(from_a_page, 403, "a browser page's request was let in");
            let forgotten = b.token().to_owned();
            drop(b);
            let (status, _, _) = post(&url, Some(&forgotten), None, initialize_body).await;
            assert_eq!(status, 401, "a stopped thread's token was let in");
            drop(a);
        });
    }

    /// An argument the tool's schema refuses never reaches its host.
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
            for bad in [
                json!({"limit": 0}),
                json!({}),
                json!({"limit":1,"extra":true}),
            ] {
                let refused = call(bad.clone()).await;
                assert_eq!(refused["result"]["isError"], true, "{bad} was let through");
                let text = refused["result"]["content"][0]["text"]
                    .as_str()
                    .expect("a reason");
                assert!(text.starts_with("invalid tool argument at `"), "{text}");
            }
            assert_eq!(ready.calls.load(Ordering::SeqCst), 0);
            let served = call(json!({"limit": 3})).await;
            assert_eq!(served["result"]["structuredContent"]["seen"]["limit"], 3);
            assert_eq!(ready.calls.load(Ordering::SeqCst), 1);
        });
    }
}
