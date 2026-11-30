// SPDX-License-Identifier: Apache-2.0

//! `atomic-admin`: atomic's human-only actions, served over MCP on a Unix
//! stream socket in the project's private state.
//!
//! The `atomic` server ([`crate::codex`]'s model-safe tools) is offered to
//! atom threads; this one never is. No thread's configuration names it, and
//! it is not on Codex's app-server at all, so `mcpServer/tool/call` on any
//! thread cannot reach it either. A person's own client talks MCP to it
//! directly, over its socket.
//!
//! What protects its tools is the human credential, not the socket: every
//! `tools/call` carries the operator's credential in its `_meta`, under
//! [`CREDENTIAL_META`], and the host checks it against the verifier the
//! person enrolled before it acts. The credential lives in the OS keyring,
//! which an atom's sandbox cannot reach (see [`crate::credential`]).
//!
//! The socket is a layer of its own, in front of that:
//!
//! - It is `<private>/admin.sock`, in the project's private state, which
//!   every atom's sandbox denies on Linux (see [`crate::codex::StateGuard`]):
//!   an atom's command cannot see it to reach it.
//! - It is a stream socket. A command with no network is refused every
//!   `connect` by Codex's filter, but not a datagram `sendmsg`; one whose
//!   network goes through atomic's proxy may connect over IP and is refused
//!   Unix sockets altogether. A datagram sent to a stream socket's path is
//!   refused by the kernel (`EPROTOTYPE`), wherever the socket is.
//!
//! The client checks the server before it sends a credential: the private
//! directory, as opened, is its owner's alone, and the caller can ask
//! [`AdminClient::peer_pid`] which process answered.
//!
//! A connection has [`INITIALIZE_DEADLINE`] to open its MCP session and is
//! closed once it has sent nothing for [`IDLE_LIMIT`], so connections that
//! say nothing cannot hold every one of the [`MAX_CONNECTIONS`] places.
//!
//! This module is built only on Linux, where atomic has verified both layers
//! and keeps credentials. On macOS an exec atom's commands have run
//! unconfined, and no operator credential is kept there
//! ([`crate::credential::protected_platform`]), so there is no `atomic-admin`
//! there until macOS keeps one.
//!
//! The tools are listed in [`TOOLS`]. A tool's arguments are checked against
//! its full JSON Schema here, before the host sees them. A decision names a
//! client-made command id, so a call sent again acts once.

use rmcp::ErrorData;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The server's name, as its clients see it.
pub const SERVER_NAME: &str = "atomic-admin";

/// The socket's name in the project's private directory.
pub const SOCKET_NAME: &str = "admin.sock";

/// The `_meta` key every call's human credential is under:
/// `{"user": "<account>", "secret": "<the enrolled secret>"}`.
pub const CREDENTIAL_META: &str = "atomic/credential";

/// The largest tool argument accepted, serialized.
pub const MAX_ARGUMENT_BYTES: usize = 64 * 1024;

/// The longest text a decision's gate, command id, proposal or comment may
/// be, as its tool's schema says.
pub const MAX_TEXT_CHARS: usize = 4096;

/// The most connections the server holds open at once; one more is closed
/// as soon as it is accepted.
pub const MAX_CONNECTIONS: usize = 16;

/// How long a connection has to open its MCP session (shorter in this
/// crate's own tests).
pub const INITIALIZE_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};

/// How long a connection may send nothing before it is closed (shorter in
/// this crate's own tests, though longer than a stop's grace and its time
/// for late calls, so a stop, not the limit, ends a connection held through
/// one). A client waiting for an answer sends nothing, so this is well past
/// the client's own patience for one.
pub const IDLE_LIMIT: Duration = if cfg!(test) {
    Duration::from_secs(6)
} else {
    Duration::from_secs(120)
};

/// How long a client waits for the server's answer to one message.
const CLIENT_PATIENCE: Duration = Duration::from_secs(60);

/// How long a stopping server goes on serving its open connections, as
/// long as calls are still coming.
pub const STOP_GRACE: Duration = Duration::from_secs(3);

/// How long a stopping server's connections must be without a call before
/// it moves on sooner than [`STOP_GRACE`], or [`STOP_CLOSE`] once it refuses
/// calls.
const STOP_QUIET: Duration = Duration::from_millis(500);

/// How long a stopping server goes on refusing calls on its open
/// connections, once its grace is over, at most; and how long, after that,
/// its connections have to send their last answers and close.
const STOP_CLOSE: Duration = Duration::from_secs(2);

/// What a call still being carried out when a stopping server's grace ends
/// is answered: its host may or may not have acted.
pub const STOPPED_MID_CALL: &str = "atomic-admin stopped while this call was being carried out, so \
     whether it acted is not known: read the gate with gates_list, or with `atomic gates list`, \
     before deciding again";

/// What a call that arrives on an open connection once a stopping server's
/// grace is over is answered: nothing was done.
pub const STOPPED: &str = "atomic-admin is stopping, with the process that served it, and did \
     nothing for this call: decide with `atomic gates approve` or `atomic gates reject`, or \
     once a process serves the project again";

/// Why a call without a credential is refused.
pub const NO_CREDENTIAL: &str = "atomic-admin acts only for a person: every call carries the \
     operator's credential in its _meta, under atomic/credential";

/// One human-only action.
#[derive(Clone, Copy, Debug)]
pub struct AdminTool {
    /// Its name.
    pub name: &'static str,
    /// What it does.
    pub description: &'static str,
    /// Its arguments' JSON Schema.
    pub schema: fn() -> Value,
}

/// Every tool `atomic-admin` lists. Run control (cancel, retry, fork,
/// pause), taking an atom over and settling an unknown outcome are not
/// built yet.
pub const TOOLS: &[AdminTool] = &[
    AdminTool {
        name: "gates_list",
        description: "List the project's gates: open ones only unless all is true.",
        schema: list_schema,
    },
    AdminTool {
        name: "gate_approve",
        description: "Approve a gate, answering it if it asks a question.",
        schema: approve_schema,
    },
    AdminTool {
        name: "gate_reject",
        description: "Reject a gate.",
        schema: reject_schema,
    },
];

fn list_schema() -> Value {
    json!({"type": "object", "additionalProperties": false,
        "properties": {"all": {"type": "boolean"}}})
}

/// What a decision names besides its answer.
fn decision_properties() -> serde_json::Map<String, Value> {
    let text = |description: &str| {
        json!({"type": "string", "minLength": 1, "maxLength": MAX_TEXT_CHARS,
        "description": description})
    };
    serde_json::Map::from_iter([
        ("gate".to_owned(), text("The gate's id.")),
        (
            "command_id".to_owned(),
            text("Your id for this decision: sent again, it acts once."),
        ),
        (
            "proposal".to_owned(),
            text("The proposal digest you looked at; the gate's own by default."),
        ),
        ("comment".to_owned(), text("A comment to record.")),
    ])
}

fn approve_schema() -> Value {
    let mut properties = decision_properties();
    properties.insert(
        "answer".to_owned(),
        json!({"description": "A question gate's answer, as its question types it."}),
    );
    json!({"type": "object", "additionalProperties": false,
        "required": ["gate", "command_id"], "properties": properties})
}

fn reject_schema() -> Value {
    json!({"type": "object", "additionalProperties": false,
        "required": ["gate", "command_id"], "properties": decision_properties()})
}

/// A person's credential as a call presents it: their account and the
/// secret they enrolled. The host checks it; nothing here trusts it.
#[derive(Clone)]
pub struct Presented {
    user: String,
    secret: String,
}

impl Presented {
    /// `user`'s credential, `secret`.
    pub fn new(user: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            user: user.into(),
            secret: secret.into(),
        }
    }

    /// The account it is for.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// The secret.
    pub fn secret(&self) -> &str {
        &self.secret
    }

    /// The credential as a call's `_meta` carries it.
    fn meta(&self) -> Value {
        json!({ CREDENTIAL_META: {"user": self.user, "secret": self.secret} })
    }

    /// The credential a call's `_meta` carries, if it carries one.
    fn from_meta(meta: &serde_json::Map<String, Value>) -> Option<Self> {
        let presented = meta.get(CREDENTIAL_META)?;
        let user = presented.get("user")?.as_str().filter(|u| !u.is_empty())?;
        let secret = presented
            .get("secret")?
            .as_str()
            .filter(|s| !s.is_empty())?;
        Some(Self::new(user, secret))
    }
}

impl std::fmt::Debug for Presented {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presented")
            .field("user", &self.user)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// What a tool's host answers.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// It acted, or read; here is what.
    Done(Value),
    /// It was refused, and nothing was done: why, and what a client may
    /// read of it, such as the decision that won a gate.
    Refused {
        /// Why.
        message: String,
        /// The refusal, as data.
        detail: Option<Value>,
    },
}

impl Reply {
    /// A refusal with no detail.
    pub fn refused(message: impl Into<String>) -> Self {
        Self::Refused {
            message: message.into(),
            detail: None,
        }
    }

    fn into_result(self) -> CallToolResult {
        match self {
            Self::Done(value @ Value::Object(_)) => CallToolResult::structured(value),
            Self::Done(value) => {
                CallToolResult::success(vec![ContentBlock::text(value.to_string())])
            }
            Self::Refused { message, detail } => {
                let mut result = CallToolResult::error(vec![ContentBlock::text(message)]);
                result.structured_content = detail;
                result
            }
        }
    }

    fn from_result(result: &Value) -> Result<Self, AdminError> {
        let refused = result["isError"].as_bool().unwrap_or(false);
        let structured = result.get("structuredContent").cloned();
        let text = result["content"]
            .as_array()
            .and_then(|c| c.first())
            .and_then(|c| c["text"].as_str())
            .map(str::to_owned);
        if refused {
            let message = text.ok_or_else(|| {
                AdminError::Protocol(format!("a refusal with no reason: {result}"))
            })?;
            return Ok(Self::Refused {
                message,
                detail: structured,
            });
        }
        match (structured, text) {
            (Some(value), _) => Ok(Self::Done(value)),
            (None, Some(text)) => Ok(Self::Done(
                serde_json::from_str(&text).unwrap_or(Value::String(text)),
            )),
            (None, None) => Err(AdminError::Protocol(format!(
                "a reply with no content: {result}"
            ))),
        }
    }
}

/// Where the human-only actions are carried out: the host checks the
/// credential and acts.
pub trait AdminHost: Send + Sync + 'static {
    /// Carry out `tool` with `arguments`, which already fit its schema, for
    /// whoever `credential` proves, once the host has checked it.
    fn call<'a>(
        &'a self,
        tool: &'a str,
        arguments: Value,
        credential: Presented,
    ) -> Pin<Box<dyn Future<Output = Reply> + Send + 'a>>;
}

/// Why the server or a client could not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    /// The private directory or the socket is not where, or what, it must
    /// be.
    #[error("atomic-admin's socket at {path}: {why}")]
    Unsafe {
        /// Where.
        path: PathBuf,
        /// What is wrong.
        why: String,
    },
    /// An I/O error.
    #[error("atomic-admin's socket at {path}: {source}")]
    Io {
        /// Where.
        path: PathBuf,
        /// The error.
        source: std::io::Error,
    },
    /// The other side did not speak atomic-admin's MCP.
    #[error("atomic-admin: {0}")]
    Protocol(String),
}

/// The private directory, opened, and the path that names the socket in
/// it: through the open directory, so a deep state directory never makes
/// the path too long for a Unix socket, and the socket is named in the
/// directory whose descriptor was checked, whatever is renamed meanwhile.
struct Placed {
    _dir: std::fs::File,
    at: PathBuf,
}

fn placed(private: &Path) -> Result<Placed, AdminError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    let io = |source| AdminError::Io {
        path: private.to_owned(),
        source,
    };
    let dir = std::fs::File::open(private).map_err(io)?;
    // What was opened, not what the path names now: a directory of this
    // user's alone.
    let meta = dir.metadata().map_err(io)?;
    // `scripts/controls/admin-private-descriptor.row` switches this off.
    let alone =
        meta.is_dir() && meta.uid() == crate::state::effective_uid() && meta.mode() & 0o077 == 0;
    if !alone {
        return Err(AdminError::Unsafe {
            path: private.to_owned(),
            why: format!(
                "is not a directory its owner alone can enter (mode {:o}, owner {})",
                meta.mode() & 0o7777,
                meta.uid()
            ),
        });
    }
    let at = PathBuf::from(format!("/proc/self/fd/{}/{SOCKET_NAME}", dir.as_raw_fd()));
    Ok(Placed { _dir: dir, at })
}

/// A running `atomic-admin` server. Dropping it stops it and removes its
/// socket; a process that exits without dropping it leaves the socket, which
/// then refuses connections, and the next server there replaces it.
pub struct AdminServer {
    socket: PathBuf,
    cancellation: CancellationToken,
    /// The task that accepts connections, which ends once `accepting` is
    /// cancelled.
    accepted: Option<tokio::task::JoinHandle<()>>,
    /// What the stopping server and its connections share.
    shared: Arc<Shared>,
    placed: Placed,
    /// The socket's device and inode, so a drop removes this server's
    /// socket and never one that replaced it.
    bound: (u64, u64),
}

impl AdminServer {
    /// Where the socket is.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Stop, answering every call a client sends, within a bound:
    ///
    /// 1. No new connection is accepted. With none open, the rest is
    ///    skipped.
    /// 2. The open ones are served as before while calls keep coming, until
    ///    none has been carried out or come for [`STOP_QUIET`], counted from
    ///    the stop's start at the earliest, and for at most [`STOP_GRACE`].
    /// 3. Then a call still being carried out is answered
    ///    [`STOPPED_MID_CALL`], since its host may have acted, and every
    ///    call that arrives on an open connection is answered [`STOPPED`],
    ///    having done nothing, until none has come for [`STOP_QUIET`], and
    ///    for at most [`STOP_CLOSE`].
    /// 4. The connections send what they answered and close, within a
    ///    further [`STOP_CLOSE`]. The socket goes last.
    ///
    /// So it takes at most [`STOP_GRACE`] and twice [`STOP_CLOSE`].
    pub async fn stop(mut self) {
        self.shared.accepting.cancel();
        if let Some(accepted) = self.accepted.take() {
            let _ = accepted.await;
        }
        let all = u32::try_from(MAX_CONNECTIONS).unwrap_or(u32::MAX);
        // `scripts/controls/admin-stop-none-open.row` switches this off.
        if self.shared.open.available_permits() == MAX_CONNECTIONS {
            self.shared.closing.cancel();
            self.cancellation.cancel();
            return;
        }
        // A call a client sent just before is still to be read: the quiet
        // is counted from now at the earliest.
        self.shared.touch();
        // `scripts/controls/admin-stop-serves.row` switches this off.
        self.shared.settle(STOP_GRACE).await;
        self.shared.closing.cancel();
        self.shared.touch();
        // `scripts/controls/admin-stop-refuses-late.row` switches this off.
        self.shared.settle(STOP_CLOSE).await;
        // The sessions end, each sending what its handlers answered first.
        self.cancellation.cancel();
        let _ = tokio::time::timeout(STOP_CLOSE, self.shared.open.acquire_many(all)).await;
    }
}

/// What a server and its connections share while it runs and as it stops.
struct Shared {
    /// Cancelled when the server takes no new connection.
    accepting: CancellationToken,
    /// Cancelled once a stopping server's grace is over: a call still being
    /// carried out is answered [`STOPPED_MID_CALL`], and a new one
    /// [`STOPPED`].
    closing: CancellationToken,
    /// The calls being carried out now.
    calls: std::sync::atomic::AtomicUsize,
    /// When a call last began or ended.
    last: std::sync::Mutex<tokio::time::Instant>,
    /// One permit for each connection the server may hold.
    open: Arc<tokio::sync::Semaphore>,
}

impl Shared {
    fn new() -> Self {
        Self {
            accepting: CancellationToken::new(),
            closing: CancellationToken::new(),
            calls: std::sync::atomic::AtomicUsize::new(0),
            last: std::sync::Mutex::new(tokio::time::Instant::now()),
            open: Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS)),
        }
    }

    fn in_flight(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn since_last(&self) -> Duration {
        self.last
            .lock()
            .map(|last| last.elapsed())
            .unwrap_or_default()
    }

    fn touch(&self) {
        if let Ok(mut last) = self.last.lock() {
            *last = tokio::time::Instant::now();
        }
    }

    /// Wait until no call has been carried out or come for [`STOP_QUIET`],
    /// or `at_most` has passed.
    async fn settle(&self, at_most: Duration) {
        let started = tokio::time::Instant::now();
        while started.elapsed() < at_most {
            if self.in_flight() == 0 && self.since_last() >= STOP_QUIET {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// One call being carried out, counted in [`Shared`] while it lives.
struct InFlight(Arc<Shared>);

impl InFlight {
    fn new(shared: &Arc<Shared>) -> Self {
        shared
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        shared.touch();
        Self(Arc::clone(shared))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.touch();
        self.0
            .calls
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for AdminServer {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        self.shared.accepting.cancel();
        self.shared.closing.cancel();
        self.cancellation.cancel();
        if std::fs::symlink_metadata(&self.placed.at)
            .is_ok_and(|m| (m.dev(), m.ino()) == self.bound)
        {
            let _ = std::fs::remove_file(&self.placed.at);
        }
    }
}

/// One tool, its schema compiled.
struct Compiled {
    tool: AdminTool,
    validator: jsonschema::Validator,
    listed: Tool,
}

fn compiled() -> Result<Arc<Vec<Compiled>>, AdminError> {
    TOOLS
        .iter()
        .map(|tool| {
            let schema = (tool.schema)();
            let validator = jsonschema::validator_for(&schema).map_err(|e| {
                AdminError::Protocol(format!("compile the `{}` tool's schema: {e}", tool.name))
            })?;
            let Value::Object(object) = schema else {
                return Err(AdminError::Protocol(format!(
                    "the `{}` tool's schema is not an object",
                    tool.name
                )));
            };
            Ok(Compiled {
                tool: *tool,
                validator,
                listed: Tool::new(tool.name, tool.description, Arc::new(object)),
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Arc::new)
}

/// Serve `atomic-admin` for `host` on a stream socket in `private`, the
/// project's private directory, on the current runtime, until the returned
/// server is dropped or the runtime ends.
///
/// Refused when `private` is not a directory its owner alone
/// can enter (as [`crate::state`] makes the private state); and when its
/// socket's name holds anything but a socket. A socket there is one an
/// earlier holder of the project's execution lock left: only that holder
/// serves, so it is replaced.
pub fn serve(private: &Path, host: Arc<dyn AdminHost>) -> Result<AdminServer, AdminError> {
    let unsafe_at = |why: String| AdminError::Unsafe {
        path: private.to_owned(),
        why,
    };
    // `scripts/controls/admin-socket-private.row` switches this off.
    match crate::state::existing_private_dir(private) {
        Ok(true) => {}
        Ok(false) => return Err(unsafe_at("the private directory is not there".into())),
        Err(e) => return Err(unsafe_at(e.to_string())),
    }
    serve_placed(private, host)
}

fn serve_placed(private: &Path, host: Arc<dyn AdminHost>) -> Result<AdminServer, AdminError> {
    use std::os::unix::fs::FileTypeExt;
    let tools = compiled()?;
    let placed = placed(private)?;
    let socket = private.join(SOCKET_NAME);
    let io = |source| AdminError::Io {
        path: socket.clone(),
        source,
    };
    match std::fs::symlink_metadata(&placed.at) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(&placed.at).map_err(io)?,
        Ok(_) => {
            return Err(AdminError::Unsafe {
                path: socket,
                why: "holds something other than a socket; atomic serves its socket nowhere \
                      else"
                    .into(),
            });
        }
        Err(e) => return Err(io(e)),
    }
    let listener = std::os::unix::net::UnixListener::bind(&placed.at).map_err(io)?;
    let bound = {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&placed.at).map_err(io)?;
        (meta.dev(), meta.ino())
    };
    listener.set_nonblocking(true).map_err(io)?;
    let listener = tokio::net::UnixListener::from_std(listener).map_err(io)?;
    let cancellation = CancellationToken::new();
    let shared = Arc::new(Shared::new());
    let accepted = tokio::spawn(accept(
        listener,
        host,
        tools,
        cancellation.clone(),
        Arc::clone(&shared),
    ));
    Ok(AdminServer {
        socket,
        cancellation,
        accepted: Some(accepted),
        shared,
        placed,
        bound,
    })
}

/// Accept connections until `cancellation`, at most [`MAX_CONNECTIONS`]
/// at once, each an MCP session of its own.
async fn accept(
    listener: tokio::net::UnixListener,
    host: Arc<dyn AdminHost>,
    tools: Arc<Vec<Compiled>>,
    cancellation: CancellationToken,
    shared: Arc<Shared>,
) {
    use rmcp::ServiceExt;
    let open = Arc::clone(&shared.open);
    loop {
        let accepted = tokio::select! {
            biased;
            () = cancellation.cancelled() => return,
            // `scripts/controls/admin-stop-accepting.row` switches this off.
            () = shared.accepting.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, _)) = accepted else {
            // A connection that failed before it was accepted, or a lack
            // of descriptors: wait a little rather than spin.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        // `scripts/controls/admin-connections.row` switches this off.
        let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let handler = Handler {
            host: Arc::clone(&host),
            tools: Arc::clone(&tools),
            shared: Arc::clone(&shared),
        };
        let cancellation = cancellation.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let (read, write) = tokio::io::split(stream);
            let read = Idle::new(read, IDLE_LIMIT);
            // `scripts/controls/admin-initialize-deadline.row` switches this off.
            let opened = tokio::time::timeout(INITIALIZE_DEADLINE, handler.serve((read, write)));
            if let Ok(Ok(running)) = opened.await {
                // Stopping ends the session by its own token, so it sends
                // what its handlers have answered before it closes.
                let session = running.cancellation_token();
                let waiting = running.waiting();
                tokio::pin!(waiting);
                tokio::select! {
                    _ = &mut waiting => {}
                    () = cancellation.cancelled() => {
                        session.cancel();
                        let _ = waiting.await;
                    }
                }
            }
        });
    }
}

/// A connection's reading side, which fails once it has read nothing for
/// its limit, so the session over it ends.
struct Idle<R> {
    inner: R,
    limit: Duration,
    deadline: Pin<Box<tokio::time::Sleep>>,
}

impl<R> Idle<R> {
    fn new(inner: R, limit: Duration) -> Self {
        Self {
            inner,
            limit,
            deadline: Box::pin(tokio::time::sleep(limit)),
        }
    }
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Idle<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::task::Poll;
        let before = buf.filled().len();
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(read) => {
                if buf.filled().len() > before {
                    let next = tokio::time::Instant::now() + this.limit;
                    this.deadline.as_mut().reset(next);
                }
                Poll::Ready(read)
            }
            // `scripts/controls/admin-idle-limit.row` switches this off.
            Poll::Pending => match this.deadline.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the connection sent nothing for too long",
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// The MCP side of one connection.
#[derive(Clone)]
struct Handler {
    host: Arc<dyn AdminHost>,
    tools: Arc<Vec<Compiled>>,
    shared: Arc<Shared>,
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION")))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.is_some_and(|r| r.cursor.is_some()) {
            return Err(ErrorData::invalid_params(
                "atomic-admin's tools are listed in one page",
                None,
            ));
        }
        Ok(ListToolsResult::with_all_items(
            self.tools.iter().map(|t| t.listed.clone()).collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some(tool) = self.tools.iter().find(|t| t.tool.name == request.name) else {
            return Err(ErrorData::invalid_params(
                format!("`{}` is not an atomic-admin tool", request.name),
                None,
            ));
        };
        let _counted = InFlight::new(&self.shared);
        // `scripts/controls/admin-stopped-refused.row` switches this off.
        if self.shared.closing.is_cancelled() {
            return Ok(Reply::refused(STOPPED).into_result().into());
        }
        let Some(credential) = Presented::from_meta(&context.meta) else {
            return Ok(Reply::refused(NO_CREDENTIAL).into_result().into());
        };
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        // The stop first: once it closes, the host's call is polled no more.
        let reply = tokio::select! {
            biased;
            // `scripts/controls/admin-stop-mid-call.row` switches this off.
            () = self.shared.closing.cancelled() => Reply::refused(STOPPED_MID_CALL),
            reply = call(self.host.as_ref(), tool, arguments, credential) => reply,
        };
        Ok(reply.into_result().into())
    }
}

/// Run one call: its arguments are bounded and checked against the tool's
/// full schema before its host sees them.
async fn call(
    host: &dyn AdminHost,
    tool: &Compiled,
    arguments: Value,
    credential: Presented,
) -> Reply {
    match serde_json::to_vec(&arguments) {
        // `scripts/controls/admin-argument-size.row` switches this off.
        Ok(bytes) if bytes.len() <= MAX_ARGUMENT_BYTES => {}
        Ok(_) => {
            return Reply::refused(format!("tool argument exceeds {MAX_ARGUMENT_BYTES} bytes"));
        }
        Err(e) => return Reply::refused(format!("invalid tool argument: {e}")),
    }
    // `scripts/controls/admin-schema.row` switches this off.
    if let Err(e) = tool.validator.validate(&arguments) {
        // Bounded: the error can quote the argument, which may be long.
        return Reply::refused(format!(
            "invalid tool argument at `{}`: {}",
            e.instance_path(),
            crate::redact::bounded(&e.to_string(), 200)
        ));
    }
    host.call(tool.tool.name, arguments, credential).await
}

/// A client's connection to `atomic-admin`, speaking its MCP over the
/// socket, one call at a time.
pub struct AdminClient {
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
    next: u64,
    peer: Option<i32>,
}

impl AdminClient {
    /// Connect to the server for the project whose private directory is
    /// `private`, and open an MCP session. `None` when none is serving:
    /// its socket is not there, or it is one a holder that has stopped
    /// left, which refuses connections. Any other failure is an error.
    pub async fn connect(private: &Path) -> Result<Option<Self>, AdminError> {
        let placed = match placed(private) {
            Err(AdminError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            other => other?,
        };
        let socket = private.join(SOCKET_NAME);
        let stream = match tokio::net::UnixStream::connect(&placed.at).await {
            Ok(stream) => stream,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(source) => {
                return Err(AdminError::Io {
                    path: socket,
                    source,
                });
            }
        };
        drop(placed);
        let peer = stream
            .peer_cred()
            .map_err(|source| AdminError::Io {
                path: socket.clone(),
                source,
            })?
            .pid();
        let (read, write) = stream.into_split();
        use tokio::io::AsyncBufReadExt;
        let mut client = Self {
            lines: tokio::io::BufReader::new(read).lines(),
            write,
            next: 0,
            peer,
        };
        client.initialize().await?;
        Ok(Some(client))
    }

    async fn send(&mut self, message: &Value) -> Result<(), AdminError> {
        use tokio::io::AsyncWriteExt;
        let line = format!("{message}\n");
        self.write
            .write_all(line.as_bytes())
            .await
            .map_err(|e| AdminError::Protocol(format!("send: {e}")))
    }

    /// Send a request and read its answer, its `result` or why it failed.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, AdminError> {
        self.next += 1;
        let id = self.next;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = tokio::time::timeout(CLIENT_PATIENCE, self.lines.next_line())
                .await
                .map_err(|_| AdminError::Protocol(format!("no answer to {method} in time")))?
                .map_err(|e| AdminError::Protocol(format!("read: {e}")))?
                .ok_or_else(|| AdminError::Protocol(format!("closed before answering {method}")))?;
            let message: Value = serde_json::from_str(&line)
                .map_err(|e| AdminError::Protocol(format!("not JSON-RPC: {e}")))?;
            // Notifications, and anything not this request's answer, are
            // passed over.
            if message.get("id") != Some(&json!(id)) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(AdminError::Protocol(format!(
                    "{method}: {}",
                    error["message"].as_str().unwrap_or("refused")
                )));
            }
            return message
                .get("result")
                .cloned()
                .ok_or_else(|| AdminError::Protocol(format!("{method}: no result")));
        }
    }

    async fn initialize(&mut self) -> Result<(), AdminError> {
        let info = self
            .request(
                "initialize",
                json!({"protocolVersion": "2025-06-18", "capabilities": {},
                       "clientInfo": {"name": "atomic", "version": env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        if info["serverInfo"]["name"] != SERVER_NAME {
            return Err(AdminError::Protocol(format!(
                "the socket answers as {}, not {SERVER_NAME}",
                info["serverInfo"]["name"]
            )));
        }
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await
    }

    /// The process that answered, as the kernel says, if it says: the one to
    /// compare with whoever should be serving before sending a credential.
    pub fn peer_pid(&self) -> Option<i32> {
        self.peer
    }

    /// The tools the server lists, by name.
    pub async fn tools(&mut self) -> Result<Vec<String>, AdminError> {
        let listed = self.request("tools/list", json!({})).await?;
        Ok(listed["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect())
    }

    /// Call `tool` with `arguments`, presenting `credential`, or none.
    pub async fn call(
        &mut self,
        tool: &str,
        arguments: Value,
        credential: Option<&Presented>,
    ) -> Result<Reply, AdminError> {
        let mut params = json!({"name": tool, "arguments": arguments});
        if let Some(credential) = credential {
            params["_meta"] = credential.meta();
        }
        let result = self.request("tools/call", params).await?;
        Reply::from_result(&result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A host that records what it was called with and answers `{"ok":
    /// true}`, or refuses a secret other than `right`.
    #[derive(Default)]
    struct Recording {
        calls: Mutex<Vec<(String, Value, String)>>,
    }

    impl AdminHost for Recording {
        fn call<'a>(
            &'a self,
            tool: &'a str,
            arguments: Value,
            credential: Presented,
        ) -> Pin<Box<dyn Future<Output = Reply> + Send + 'a>> {
            Box::pin(async move {
                if credential.secret() != "right" {
                    return Reply::refused("the credential is not the one enrolled");
                }
                self.calls.lock().expect("calls").push((
                    tool.to_owned(),
                    arguments,
                    credential.user().to_owned(),
                ));
                Reply::Done(json!({"ok": true}))
            })
        }
    }

    fn private(scratch: &Path) -> PathBuf {
        let private = scratch.join("private");
        crate::state::private_dir(&private).expect("private");
        private
    }

    /// The socket's type, as the kernel has it.
    fn socket_type(path: &Path) -> i32 {
        use std::os::fd::AsRawFd;
        let stream = std::os::unix::net::UnixStream::connect(path).expect("connect");
        let mut kind: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        #[allow(unsafe_code)]
        // SAFETY: `kind` and `len` are valid for the call; the descriptor
        // is open.
        let r = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut kind).cast(),
                &raw mut len,
            )
        };
        assert_eq!(r, 0, "getsockopt: {}", std::io::Error::last_os_error());
        kind
    }

    /// The server's socket is a stream socket in the private directory, and
    /// a datagram sent to its path is refused by the kernel; its tools are
    /// exactly [`TOOLS`].
    #[test]
    fn the_socket_is_a_stream_socket_in_the_private_directory() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stream");
            let private = private(&scratch);
            let host = Arc::new(Recording::default());
            let server = serve(&private, host).expect("serve");
            assert_eq!(server.socket(), private.join(SOCKET_NAME));
            let placed = placed(&private).expect("placed");
            assert_eq!(socket_type(&placed.at), libc::SOCK_STREAM);
            let datagram = std::os::unix::net::UnixDatagram::unbound().expect("a datagram socket");
            let sent = datagram.send_to(b"approve", &placed.at);
            let refused = sent.expect_err("a datagram reached the stream socket");
            assert_eq!(refused.raw_os_error(), Some(libc::EPROTOTYPE), "{refused}");
            let mut client = AdminClient::connect(&private)
                .await
                .expect("connect")
                .expect("served");
            let names = client.tools().await.expect("tools");
            let expected: Vec<&str> = TOOLS.iter().map(|t| t.name).collect();
            assert_eq!(names, expected);
            drop(client);
            drop(server);
            assert!(
                std::fs::symlink_metadata(private.join(SOCKET_NAME)).is_err(),
                "a stopped server left its socket"
            );
        });
    }

    /// A call with no credential, or one with an empty secret, never reaches
    /// the host; one whose arguments the schema refuses never does either;
    /// a credential the host refuses is refused; and a call that fits
    /// reaches it with the credential's account.
    #[test]
    fn every_call_needs_a_credential_and_arguments_that_fit() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-credential");
            let private = private(&scratch);
            let host = Arc::new(Recording::default());
            let _server = serve(&private, host.clone()).expect("serve");
            let mut client = AdminClient::connect(&private)
                .await
                .expect("connect")
                .expect("served");
            let approve = json!({"gate": "run:ship", "command_id": "c1"});
            for credential in [
                None,
                Some(Presented::new("dev", "")),
                Some(Presented::new("", "right")),
            ] {
                let reply = client
                    .call("gate_approve", approve.clone(), credential.as_ref())
                    .await
                    .expect("a reply");
                assert_eq!(reply, Reply::refused(NO_CREDENTIAL), "{credential:?}");
            }
            let wrong = Presented::new("dev", "wrong");
            assert_eq!(
                client
                    .call("gate_approve", approve.clone(), Some(&wrong))
                    .await
                    .expect("a reply"),
                Reply::refused("the credential is not the one enrolled")
            );
            let right = Presented::new("dev", "right");
            for bad in [
                json!({"gate": "run:ship"}),
                json!({"gate": "run:ship", "command_id": "c1", "by": "local:root"}),
                json!({"gate": "", "command_id": "c1"}),
            ] {
                let Reply::Refused { message, .. } = client
                    .call("gate_approve", bad.clone(), Some(&right))
                    .await
                    .expect("a reply")
                else {
                    panic!("{bad} was let through");
                };
                assert!(
                    message.starts_with("invalid tool argument at `"),
                    "{message}"
                );
            }
            let large = json!({"gate": "run:ship", "command_id": "c1",
                "answer": "x".repeat(MAX_ARGUMENT_BYTES)});
            assert_eq!(
                client
                    .call("gate_approve", large, Some(&right))
                    .await
                    .expect("a reply"),
                Reply::refused(format!("tool argument exceeds {MAX_ARGUMENT_BYTES} bytes"))
            );
            let unknown = client
                .call("policy_set", json!({}), Some(&right))
                .await
                .expect_err("an unknown tool");
            assert!(
                unknown
                    .to_string()
                    .contains("`policy_set` is not an atomic-admin tool"),
                "{unknown}"
            );
            assert!(host.calls.lock().expect("calls").is_empty());
            assert_eq!(
                client
                    .call("gate_approve", approve.clone(), Some(&right))
                    .await
                    .expect("a reply"),
                Reply::Done(json!({"ok": true}))
            );
            assert_eq!(
                *host.calls.lock().expect("calls"),
                [("gate_approve".to_owned(), approve, "dev".to_owned())]
            );
        });
    }

    /// The socket is served only in a directory its owner alone can enter:
    /// not through a link to an open one, not where something other than a
    /// socket holds its name, and not in a directory that is not there. A
    /// socket left there is replaced.
    #[test]
    fn the_socket_is_placed_only_in_a_private_directory() {
        use std::os::unix::fs::PermissionsExt;
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-placement");
            let open = scratch.join("open");
            std::fs::create_dir(&open).expect("open");
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).expect("mode");
            let link = scratch.join("link");
            std::os::unix::fs::symlink(&open, &link).expect("link");
            let host: Arc<dyn AdminHost> = Arc::new(Recording::default());
            let refused = serve(&link, Arc::clone(&host))
                .err()
                .expect("a link to an open directory");
            assert!(
                matches!(&refused, AdminError::Unsafe { why, .. } if why.contains("is a symbolic link")),
                "{refused}"
            );
            assert!(!open.join(SOCKET_NAME).exists(), "served through the link");

            let looped = scratch.join("loop");
            std::os::unix::fs::symlink(&looped, &looped).expect("a link to itself");
            let refused = serve(&looped, Arc::clone(&host))
                .err()
                .expect("a link loop");
            assert!(matches!(refused, AdminError::Unsafe { .. }), "{refused}");

            let missing = scratch.join("missing");
            let refused = serve(&missing, Arc::clone(&host))
                .err()
                .expect("no directory");
            assert!(
                matches!(&refused, AdminError::Unsafe { why, .. } if why == "the private directory is not there"),
                "{refused}"
            );

            // Private, but this process cannot enter it: refused, not served
            // somewhere else. Run as root, this fails.
            let shut = scratch.join("shut");
            std::fs::create_dir(&shut).expect("shut");
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).expect("mode");
            let refused = serve(&shut, Arc::clone(&host)).err();
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).expect("mode");
            let refused = refused.expect("a directory this process cannot enter");
            assert!(
                matches!(&refused, AdminError::Io { source, .. }
                    if source.kind() == std::io::ErrorKind::PermissionDenied),
                "{refused}"
            );
            assert!(!shut.join(SOCKET_NAME).exists());

            let private = private(&scratch);
            std::fs::create_dir(private.join(SOCKET_NAME)).expect("a directory in its place");
            let refused = serve(&private, Arc::clone(&host))
                .err()
                .expect("something else there");
            assert!(
                matches!(&refused, AdminError::Unsafe { why, .. } if why.starts_with("holds something other than a socket")),
                "{refused}"
            );
            std::fs::remove_dir(private.join(SOCKET_NAME)).expect("remove");

            // One an earlier holder left, which refuses connections.
            drop(
                std::os::unix::net::UnixListener::bind(&placed(&private).expect("placed").at)
                    .expect("left"),
            );
            assert!(
                AdminClient::connect(&private)
                    .await
                    .expect("connect")
                    .is_none()
            );
            let earlier = serve(&private, Arc::clone(&host)).expect("a left socket is replaced");
            assert!(
                AdminClient::connect(&private)
                    .await
                    .expect("connect")
                    .is_some()
            );
            // A later server's socket is its own: the earlier one's drop
            // leaves it.
            let _later = serve(&private, host).expect("replaced again");
            drop(earlier);
            assert!(
                AdminClient::connect(&private)
                    .await
                    .expect("connect")
                    .is_some()
            );
        });
    }

    // A connection held through a stop is ended by the stop, never by the
    // idle limit, in this crate's tests too.
    const _: () = assert!(IDLE_LIMIT.as_millis() > STOP_GRACE.as_millis() + STOP_CLOSE.as_millis());

    /// A host whose calls each wait for a permit of `release`, saying when
    /// one has begun, and record what they were.
    struct Held {
        begun: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
        calls: Mutex<Vec<String>>,
    }

    impl Held {
        fn new() -> Self {
            Self {
                begun: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
                calls: Mutex::new(Vec::new()),
            }
        }

        /// Wait until `n` more calls have begun, failing after a while
        /// rather than waiting for one that never comes.
        async fn begun(&self, n: u32) {
            tokio::time::timeout(Duration::from_secs(10), self.begun.acquire_many(n))
                .await
                .expect("the calls began")
                .expect("open")
                .forget();
        }
    }

    impl AdminHost for Held {
        fn call<'a>(
            &'a self,
            tool: &'a str,
            _arguments: Value,
            _credential: Presented,
        ) -> Pin<Box<dyn Future<Output = Reply> + Send + 'a>> {
            Box::pin(async move {
                self.begun.add_permits(1);
                self.release.acquire().await.expect("open").forget();
                self.calls.lock().expect("calls").push(tool.to_owned());
                Reply::Done(json!({"ok": true}))
            })
        }
    }

    /// A connected client of the server in `private`.
    async fn client(private: &Path) -> AdminClient {
        AdminClient::connect(private)
            .await
            .expect("connect")
            .expect("served")
    }

    /// A server told to stop answers every call its clients sent: one being
    /// carried out when it is told, and one sent on another open connection
    /// while it stops. Both are carried out and answered for what they did,
    /// and only then is the socket gone.
    #[test]
    fn a_stopping_server_answers_the_calls_it_was_sent() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stop-answers");
            let private = private(&scratch);
            let host = Arc::new(Held::new());
            let server = serve(&private, host.clone()).expect("serve");
            let (mut first, mut second) = (client(&private).await, client(&private).await);
            let right = Presented::new("dev", "right");
            let approve = json!({"gate": "run:ship", "command_id": "c1"});
            let (credential, arguments) = (right.clone(), approve.clone());
            let held = tokio::spawn(async move {
                first
                    .call("gate_approve", arguments, Some(&credential))
                    .await
            });
            host.begun(1).await;
            let stopping = tokio::spawn(server.stop());
            // Sent once the server is stopping, on a connection it holds.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let (credential, arguments) = (right.clone(), approve.clone());
            let sent = tokio::spawn(async move {
                second
                    .call("gate_reject", arguments, Some(&credential))
                    .await
            });
            host.begun(1).await;
            host.release.add_permits(2);
            let patience = Duration::from_secs(10);
            let held = tokio::time::timeout(patience, held)
                .await
                .expect("in time")
                .expect("joined")
                .expect("the held call was answered");
            let sent = tokio::time::timeout(patience, sent)
                .await
                .expect("in time")
                .expect("joined")
                .expect("the call sent while stopping was answered");
            assert_eq!(held, Reply::Done(json!({"ok": true})));
            assert_eq!(sent, Reply::Done(json!({"ok": true})));
            tokio::time::timeout(Duration::from_secs(10), stopping)
                .await
                .expect("stopped in time")
                .expect("stopped");
            // Both calls ran; the held one can finish after the one sent
            // while stopping, so the order they were recorded in is not fixed.
            let mut calls = host.calls.lock().expect("calls").clone();
            calls.sort_unstable();
            assert_eq!(calls, ["gate_approve", "gate_reject"]);
            assert!(
                std::fs::symlink_metadata(private.join(SOCKET_NAME)).is_err(),
                "a stopped server left its socket"
            );
        });
    }

    /// A call still being carried out when a stopping server's grace ends is
    /// answered that whether it acted is not known, never that it did or did
    /// not, and the stop ends within its bound however long the call would
    /// take.
    #[test]
    fn a_call_outlasting_the_stop_is_answered_that_its_outcome_is_unknown() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stop-unknown");
            let private = private(&scratch);
            let host = Arc::new(Held::new());
            let server = serve(&private, host.clone()).expect("serve");
            let mut first = client(&private).await;
            let right = Presented::new("dev", "right");
            let held = tokio::spawn(async move {
                first
                    .call(
                        "gate_approve",
                        json!({"gate": "run:ship", "command_id": "c1"}),
                        Some(&right),
                    )
                    .await
            });
            host.begun(1).await;
            let began = tokio::time::Instant::now();
            server.stop().await;
            let took = began.elapsed();
            assert!(
                took < STOP_GRACE + STOP_CLOSE + STOP_CLOSE + Duration::from_secs(1),
                "the stop took {took:?}"
            );
            assert!(took >= STOP_GRACE, "the call had its grace: {took:?}");
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(10), held)
                    .await
                    .expect("in time")
                    .expect("joined")
                    .expect("answered"),
                Reply::refused(STOPPED_MID_CALL)
            );
            assert!(host.calls.lock().expect("calls").is_empty());
        });
    }

    /// A call sent on an open connection once a stopping server's grace is
    /// over is answered that nothing was done, and never reaches the host.
    #[test]
    fn a_call_sent_once_the_grace_is_over_is_refused_and_does_nothing() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stop-late");
            let private = private(&scratch);
            let host = Arc::new(Held::new());
            let server = serve(&private, host.clone()).expect("serve");
            let (mut first, mut idle) = (client(&private).await, client(&private).await);
            let right = Presented::new("dev", "right");
            let approve = json!({"gate": "run:ship", "command_id": "c1"});
            let (credential, arguments) = (right.clone(), approve.clone());
            // Held past the grace, so the stop refuses calls once it is over.
            let held = tokio::spawn(async move {
                first
                    .call("gate_approve", arguments, Some(&credential))
                    .await
            });
            host.begun(1).await;
            let stopping = tokio::spawn(server.stop());
            // The other connection stays open through the grace, which is as
            // long as a connection may say nothing in this crate's tests.
            tokio::time::sleep(STOP_GRACE / 2).await;
            assert_eq!(idle.tools().await.expect("tools").len(), TOOLS.len());
            let patience = STOP_GRACE + Duration::from_secs(5);
            let answered = tokio::time::timeout(patience, held)
                .await
                .expect("in time")
                .expect("joined")
                .expect("answered");
            assert_eq!(answered, Reply::refused(STOPPED_MID_CALL));
            // Sent now, on the other connection.
            let late = tokio::time::timeout(
                Duration::from_secs(10),
                idle.call("gate_reject", approve, Some(&right)),
            )
            .await
            .expect("in time")
            .expect("the late call was answered");
            assert_eq!(late, Reply::refused(STOPPED));
            assert_eq!(host.begun.available_permits(), 0, "no later call began");
            tokio::time::timeout(Duration::from_secs(10), stopping)
                .await
                .expect("stopped in time")
                .expect("stopped");
            assert!(host.calls.lock().expect("calls").is_empty());
        });
    }

    /// Once a server is stopping it takes no new connection: a client finds
    /// nothing serving there, while the open connections are still served.
    #[test]
    fn a_stopping_server_takes_no_new_connection() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stop-accept");
            let private = private(&scratch);
            let host = Arc::new(Held::new());
            let server = serve(&private, host.clone()).expect("serve");
            let mut first = client(&private).await;
            let right = Presented::new("dev", "right");
            let held = tokio::spawn(async move {
                first
                    .call(
                        "gate_approve",
                        json!({"gate": "run:ship", "command_id": "c1"}),
                        Some(&right),
                    )
                    .await
            });
            host.begun(1).await;
            let stopping = tokio::spawn(server.stop());
            tokio::time::sleep(Duration::from_millis(200)).await;
            let refused = AdminClient::connect(&private).await.expect("connect");
            assert!(refused.is_none(), "a stopping server took a connection");
            host.release.add_permits(1);
            let answered = tokio::time::timeout(Duration::from_secs(10), held)
                .await
                .expect("in time")
                .expect("joined")
                .expect("answered");
            assert_eq!(answered, Reply::Done(json!({"ok": true})));
            tokio::time::timeout(Duration::from_secs(10), stopping)
                .await
                .expect("stopped in time")
                .expect("stopped");
        });
    }

    /// A server with no connection open stops at once, with no grace to
    /// wait out.
    #[test]
    fn a_server_with_no_connection_stops_at_once() {
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-stop-idle");
            let private = private(&scratch);
            let server = serve(&private, Arc::new(Held::new())).expect("serve");
            let began = tokio::time::Instant::now();
            server.stop().await;
            let took = began.elapsed();
            assert!(took < STOP_QUIET, "the stop took {took:?}");
            assert!(
                std::fs::symlink_metadata(private.join(SOCKET_NAME)).is_err(),
                "a stopped server left its socket"
            );
        });
    }

    /// The server holds at most [`MAX_CONNECTIONS`] connections, closing
    /// the next as soon as it is accepted.
    #[test]
    fn connections_are_bounded() {
        use tokio::io::AsyncReadExt;
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-connections");
            let private = private(&scratch);
            let _server = serve(&private, Arc::new(Recording::default())).expect("serve");
            // Held: the path names the socket through its open directory.
            let placed = placed(&private).expect("placed");
            let at = placed.at.clone();
            let mut held = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                held.push(
                    tokio::net::UnixStream::connect(&at)
                        .await
                        .expect("a connection"),
                );
            }
            // Accepted in order: once the last held one is, the next is the
            // one over the bound. Closed at once, well before the deadline
            // for opening a session would close it.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut over = tokio::net::UnixStream::connect(&at)
                .await
                .expect("a connection");
            let mut byte = [0u8; 1];
            let soon = Duration::from_millis(400);
            assert!(Duration::from_millis(200) + soon < INITIALIZE_DEADLINE);
            let closed = tokio::time::timeout(soon, over.read(&mut byte)).await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a connection over the bound was held: {closed:?}"
            );
            // One freed makes room again.
            drop(held.pop());
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut client = AdminClient::connect(&private)
                .await
                .expect("connect")
                .expect("served");
            assert_eq!(client.tools().await.expect("tools").len(), TOOLS.len());
        });
    }

    /// A connection that never opens its MCP session is closed after
    /// [`INITIALIZE_DEADLINE`], and one that opened it but then sends
    /// nothing after [`IDLE_LIMIT`], so neither keeps its place.
    #[test]
    fn silent_connections_are_closed() {
        use tokio::io::AsyncReadExt;
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-silent");
            let private = private(&scratch);
            let _server = serve(&private, Arc::new(Recording::default())).expect("serve");
            let placed = placed(&private).expect("placed");
            let mut silent = tokio::net::UnixStream::connect(&placed.at)
                .await
                .expect("a connection");
            let mut byte = [0u8; 1];
            // Closed by the deadline, before the idle limit could close it.
            assert!(INITIALIZE_DEADLINE + Duration::from_secs(1) < IDLE_LIMIT);
            let closed = tokio::time::timeout(
                INITIALIZE_DEADLINE + Duration::from_secs(1),
                silent.read(&mut byte),
            )
            .await;
            assert!(
                matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
                "a connection that never initialized was held: {closed:?}"
            );

            let mut client = AdminClient::connect(&private)
                .await
                .expect("connect")
                .expect("served");
            assert_eq!(client.tools().await.expect("tools").len(), TOOLS.len());
            tokio::time::sleep(IDLE_LIMIT + Duration::from_secs(1)).await;
            let gone = client.tools().await.expect_err("an idle session was held");
            assert!(
                matches!(&gone, AdminError::Protocol(why)
                    if why.starts_with("closed before answering") || why.starts_with("send:")
                        || why.starts_with("read:")),
                "{gone}"
            );
        });
    }

    /// A client sends nothing to a socket in a directory that, as opened,
    /// others can enter, though the server once was there: it is refused
    /// before it connects.
    #[test]
    fn a_client_refuses_a_directory_others_can_enter() {
        use std::os::unix::fs::PermissionsExt;
        crate::testing::on_codex_runtime(async {
            let scratch = crate::state::TestScratch::new("admin-open-dir");
            let private = private(&scratch);
            let _server = serve(&private, Arc::new(Recording::default())).expect("serve");
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o755))
                .expect("open it");
            let refused = AdminClient::connect(&private).await;
            std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700))
                .expect("close it");
            let Err(AdminError::Unsafe { why, .. }) = refused.map(|c| c.is_some()) else {
                panic!("a client connected through a directory others can enter");
            };
            assert!(
                why.starts_with("is not a directory its owner alone can enter (mode 755"),
                "{why}"
            );
            let client = AdminClient::connect(&private).await.expect("connect");
            assert!(client.expect("served").peer_pid() == Some(std::process::id() as i32));
        });
    }
}
