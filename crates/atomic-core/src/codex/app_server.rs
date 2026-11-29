// SPDX-License-Identifier: Apache-2.0

//! Atoms as threads on Codex's app-server, hosted in atomic's own process.
//!
//! Each Codex home a process runs atoms in gets one app-server, started with
//! Codex's own entry point on a Unix socket in the project's private Codex
//! records (or, with no project state, in the Codex home), and atomic reaches
//! it over the socket as every other client does: a stock `codex --remote`
//! attached to the same socket sees the same threads. A thread is started
//! with `thread/start`, named for its step and run with `thread/name/set`,
//! and each turn sent with `turn/start` and the atom's output schema.
//!
//! What the server would otherwise decide for itself, atomic decides as its
//! host ([`AtomHost`], through Codex's `AppServerHost`): each thread's whole
//! configuration (built as [`super::converse_async`] builds it), the
//! extension registry (no host skills, the atom's native tools and nothing
//! else), the global instructions (none), the authentication and the
//! environments commands run in. The thread's events reach the turn that
//! waits on them in-process, from the host's own observer, never from the
//! server's notifications, which a busy server may drop or a slow client
//! miss. Every fact atomic keeps comes from those events or from a request's
//! reply.

use super::*;
use codex_app_server::{
    AppServerExit, AppServerHost, AppServerHostHandle, AppServerRuntimeOptions, AppServerTransport,
    PluginStartupTasks, RemoteControlStartupMode,
};
use codex_app_server_protocol::ThreadStartParams;
use codex_extension_api::{ExtensionEventSink, ExtensionRegistry, ExtensionRegistryBuilder};
use codex_protocol::ThreadId;
use codex_protocol::protocol::Event;
use futures_util::stream::{SplitSink, StreamExt};
use futures_util::{FutureExt, SinkExt};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// The key, in a `thread/start` request's `config`, that names the
/// configuration atomic built for the thread.
const THREAD_KEY: &str = "atomic.thread";

/// Why a `thread/start` that names atomic's key is refused when no thread
/// waits under the key it names.
const NO_WAITING_THREAD: &str = "atomic has no thread waiting under that key";

/// How long the server has to start listening.
const START_PATIENCE: Duration = Duration::from_secs(60);

/// How long a request waits for its reply.
const REQUEST_PATIENCE: Duration = Duration::from_secs(120);

/// One app-server for one Codex home and sign-in, hosted on the runtime
/// that started it. It stops with that runtime; stopping it sooner, and
/// atomic's own signal handling around it, are left to the process's
/// shutdown (the server is started without signal handlers of its own).
pub(super) struct Hosted {
    socket: PathBuf,
    host: Arc<AtomHost>,
    server: tokio::task::JoinHandle<std::io::Result<AppServerExit>>,
}

/// Which server a turn uses: its Codex home, and the sign-in's own home
/// when it has one, since one server has one authentication.
type ServerKey = (PathBuf, Option<PathBuf>);

static SERVERS: Mutex<Option<HashMap<ServerKey, Arc<Hosted>>>> = Mutex::new(None);

/// Held while a server is looked up and, if need be, started.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Servers started by this process, so each has a socket of its own.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// What one thread's turns hear and may call, while it runs.
struct ThreadHooks {
    events: mpsc::UnboundedSender<Event>,
    tools: Option<Arc<NativeToolContributor>>,
}

impl ThreadHooks {
    fn tools(&self) -> Option<&Arc<NativeToolContributor>> {
        self.tools.as_ref()
    }
}

type Threads = Arc<Mutex<HashMap<ThreadId, ThreadHooks>>>;

/// atomic as the app-server's host.
pub(super) struct AtomHost {
    /// The server's own configuration.
    config: Config,
    auth: Arc<AuthManager>,
    environments: Arc<EnvironmentManager>,
    instructions: Arc<dyn UserInstructionsProvider>,
    /// Configurations built for threads not yet started, by the key their
    /// `thread/start` names.
    pending: Mutex<HashMap<String, Config>>,
    threads: Threads,
}

impl AppServerHost for AtomHost {
    fn config(&self) -> Option<Config> {
        Some(self.config.clone())
    }

    fn auth_manager(&self) -> Option<Arc<AuthManager>> {
        Some(Arc::clone(&self.auth))
    }

    fn environment_manager(&self) -> Option<Arc<EnvironmentManager>> {
        Some(Arc::clone(&self.environments))
    }

    fn thread_extensions(
        &self,
        _config: &Config,
        event_sink: Arc<dyn ExtensionEventSink>,
    ) -> Option<Arc<ExtensionRegistry<Config>>> {
        // No extension gives a thread tools or context: an atom's tools are
        // the ones its file declares. The one other entry answers the
        // question Codex asks before it searches the checkout for
        // `.agents/skills` (see [`ATOMIC_NEEDS_HOST_SKILLS`]).
        let mut extensions = ExtensionRegistryBuilder::<Config>::with_event_sink(event_sink);
        extensions.skill_invocation_contributor(Arc::new(NoSkillCatalog));
        extensions.tool_contributor(Arc::new(ThreadTools(Arc::clone(&self.threads))));
        Some(Arc::new(extensions.build()))
    }

    fn user_instructions(&self) -> Option<Arc<dyn UserInstructionsProvider>> {
        Some(Arc::clone(&self.instructions))
    }

    fn thread_config<'a>(
        &'a self,
        params: &'a ThreadStartParams,
    ) -> futures_util::future::BoxFuture<'a, Option<Result<Config, String>>> {
        let key = params.config.as_ref().and_then(|c| c.get(THREAD_KEY));
        let waiting = key
            .and_then(Value::as_str)
            .and_then(|key| self.pending.lock().expect("pending threads").remove(key));
        let answer = match (key, waiting) {
            // A thread some other client starts is the server's to configure.
            (None, _) => None,
            (Some(_), Some(config)) => Some(Ok(config)),
            // Never a thread on Codex's own configuration in its place.
            // `scripts/controls/hosted-thread-key.row` switches this off.
            (Some(_), None) => Some(Err(NO_WAITING_THREAD.to_owned())),
        };
        Box::pin(std::future::ready(answer))
    }

    fn on_thread_event(&self, thread_id: ThreadId, event: &Event) {
        let threads = self.threads.lock().expect("hosted threads");
        if let Some(hooks) = threads.get(&thread_id) {
            // A turn that stopped listening has nothing left to hear.
            let _ = hooks.events.send(event.clone());
        }
    }
}

/// The native tools of whichever thread asks.
struct ThreadTools(Threads);

impl ToolContributor for ThreadTools {
    fn tools(
        &self,
        session_store: &codex_extension_api::ExtensionData,
        thread_store: &codex_extension_api::ExtensionData,
    ) -> Vec<Arc<dyn for<'call> ToolExecutor<ToolCall<'call>>>> {
        let Ok(thread_id) = ThreadId::from_string(thread_store.level_id()) else {
            return Vec::new();
        };
        let threads = self.0.lock().expect("hosted threads");
        // Only the asking thread's own: another client's thread on this
        // server, or another atom's, gets none of an atom's tools.
        // `scripts/controls/hosted-thread-tools.row` switches this off.
        let own = threads.get(&thread_id).and_then(ThreadHooks::tools);
        match own {
            Some(tools) => tools.tools(session_store, thread_store),
            None => Vec::new(),
        }
    }
}

/// Everything a server needs that is the same for every thread it runs.
pub(super) struct ServerPlan<'a> {
    pub(super) paths: &'a CodexPaths,
    /// The project's Codex home, as each thread's configuration names it.
    pub(super) codex_home: &'a Path,
    /// Where the server keeps what it records of threads: the project's
    /// private Codex records when it has them, which every project's
    /// commands are denied, or else its Codex home.
    pub(super) records: Option<&'a Path>,
    pub(super) endpoint: &'a ModelEndpoint,
    /// A thread's configuration, which the server's is made from.
    pub(super) config: &'a Config,
    /// Where threads' global instructions come from.
    pub(super) instructions: Arc<dyn UserInstructionsProvider>,
    /// Where the server's socket is advertised: the project's state
    /// directory, or, with no project state, the Codex home.
    pub(super) socket_dir: &'a Path,
}

impl Hosted {
    /// The running server for `plan`, started if there is none.
    pub(super) async fn for_plan(plan: ServerPlan<'_>) -> anyhow::Result<Arc<Self>> {
        let key: ServerKey = (
            plan.codex_home.to_owned(),
            plan.endpoint
                .sign_in
                .as_ref()
                .map(|s| s.auth_home().to_path_buf()),
        );
        // One start at a time, so two turns never start two servers for
        // one home.
        let _starting = STARTING.lock().await;
        if let Some(running) = SERVERS
            .lock()
            .expect("hosted servers")
            .get_or_insert_with(HashMap::new)
            .get(&key)
            .filter(|s| !s.server.is_finished())
        {
            return Ok(Arc::clone(running));
        }
        let started = Arc::new(Self::start(&plan).await?);
        SERVERS
            .lock()
            .expect("hosted servers")
            .get_or_insert_with(HashMap::new)
            .insert(key, Arc::clone(&started));
        Ok(started)
    }

    async fn start(plan: &ServerPlan<'_>) -> anyhow::Result<Self> {
        let n = STARTED.fetch_add(1, Ordering::Relaxed);
        let home = plan.records.unwrap_or(plan.codex_home);
        // The socket's link sits in the project's state directory, which no
        // denial walks: the real socket it points at is in the directory
        // Codex's sandbox masks, and a denial of anything in there leaves
        // the sandbox unable to start. Every entry of the Codex home, and
        // every link in the private state, is denied as what it points at.
        // `scripts/controls/hosted-socket-place.row` switches this off.
        let socket_dir = plan.socket_dir;
        let socket = socket_dir.join(format!("app-server-{}-{n}.sock", std::process::id()));
        // A link left by a server of an earlier process with this name.
        match std::fs::symlink_metadata(&socket) {
            Ok(_) => std::fs::remove_file(&socket)
                .with_context(|| format!("remove the stale socket {}", socket.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Anything else, such as a home atomic may not search, is no
            // sign that nothing is there.
            // `scripts/controls/hosted-socket-unseen.row` switches this off.
            Err(e) => return Err(stale_socket_unseen(e, &socket)),
        }
        let mut config = plan.config.clone();
        config.codex_home =
            AbsolutePathBuf::from_absolute_path(home).context("resolve the server's home")?;
        config.sqlite = SqliteConfig::from_sqlite_home_with_nfs_enforcement(
            config.codex_home.clone(),
            /*enforce_delete_on_nfs*/ false,
        );
        config.log_dir = config.codex_home.join("log").to_path_buf();
        config.cwd = config.codex_home.clone();
        // Threads are kept, named and listed for as long as the server runs,
        // and never written down: what a turn sends and what a provider
        // echoes back stays off the disk, as it did before atoms ran here.
        config.experimental_thread_store = ThreadStoreConfig::InMemory {
            id: format!("atomic-{}-{n}", std::process::id()),
        };
        let auth = server_auth(plan.endpoint, plan.config).await?;
        let local_runtime_paths = ExecServerRuntimeOptions::from_optional_paths(
            plan.config.codex_self_exe.clone(),
            plan.config.codex_linux_sandbox_exe.clone(),
        )?;
        let environments = Arc::new(local_environment(local_runtime_paths).await?);
        let host = Arc::new(AtomHost {
            config,
            auth,
            environments,
            instructions: Arc::clone(&plan.instructions),
            pending: Mutex::new(HashMap::new()),
            threads: Arc::new(Mutex::new(HashMap::new())),
        });
        let options = AppServerRuntimeOptions {
            plugin_startup_tasks: PluginStartupTasks::Skip,
            remote_control_startup_mode: RemoteControlStartupMode::DisabledEphemeral,
            // atomic keeps its own signal handling; stopping the server is
            // the process's shutdown.
            install_shutdown_signal_handler: false,
            host: Some(AppServerHostHandle::new(
                Arc::clone(&host) as Arc<dyn AppServerHost>
            )),
            ..AppServerRuntimeOptions::default()
        };
        let transport = AppServerTransport::UnixSocket {
            socket_path: AbsolutePathBuf::from_absolute_path(&socket)
                .context("resolve the app-server socket")?,
        };
        let mut server = tokio::spawn(codex_app_server::run_main_with_transport_options(
            plan.paths.0.clone(),
            server_overrides(plan.config),
            codex_config::LoaderOverrides::default(),
            /*strict_config*/ false,
            /*default_analytics_enabled*/ false,
            transport,
            // Atom threads are listed where Codex's terminal client lists
            // its own sessions.
            SessionSource::Cli,
            codex_websocket_auth::WebsocketAuthSettings::default(),
            options,
        ));
        let until = std::time::Instant::now() + START_PATIENCE;
        loop {
            // A whole client, so the server sees a handshake finish rather
            // than a connection dropped halfway through one.
            if Client::connect(&socket).await.is_ok() {
                break;
            }
            if server.is_finished() {
                let exit = (&mut server).await;
                bail!("Codex's app-server stopped before it listened: {exit:?}");
            }
            if std::time::Instant::now() > until {
                server.abort();
                bail!(
                    "Codex's app-server did not listen at {} within {START_PATIENCE:?}",
                    socket.display()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // atomic's own client goes to the real socket, never through the
        // advertised link, which it would otherwise follow anew each time.
        // `scripts/controls/hosted-socket-real.row` switches this off.
        let socket = match std::fs::read_link(&socket) {
            Ok(real) => socket_dir.join(real),
            // Not a link: the socket itself, as on Windows.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => socket,
            Err(e) => {
                server.abort();
                return Err(anyhow::Error::new(e).context(format!(
                    "read the app-server socket's link {}",
                    socket.display()
                )));
            }
        };
        Ok(Self {
            socket,
            host,
            server,
        })
    }

    /// The authentication every thread of this server uses.
    pub(super) fn auth(&self) -> &Arc<AuthManager> {
        &self.host.auth
    }

    /// Start a thread with `config` and `tools`, named `name`.
    pub(super) async fn start_thread(
        self: &Arc<Self>,
        config: Config,
        tools: Option<NativeToolContributor>,
        name: Option<&str>,
    ) -> anyhow::Result<HostedThread> {
        let client = Client::connect(&self.socket).await?;
        let key = thread_key()?;
        self.host
            .pending
            .lock()
            .expect("pending threads")
            .insert(key.clone(), config);
        let started = client
            .request(
                "thread/start",
                json!({ "config": { THREAD_KEY: key }, "ephemeral": false }),
            )
            .await;
        // Taken by the server, or never to be.
        self.host
            .pending
            .lock()
            .expect("pending threads")
            .remove(&key);
        let started = started.context("start Codex thread")?;
        let id = started["thread"]["id"]
            .as_str()
            .context("thread/start answered with no thread id")?
            .to_owned();
        let thread_id = ThreadId::from_string(&id).context("thread/start answered a bad id")?;
        let (events, received) = mpsc::unbounded_channel();
        self.host.threads.lock().expect("hosted threads").insert(
            thread_id,
            ThreadHooks {
                events,
                tools: tools.map(Arc::new),
            },
        );
        let thread = HostedThread {
            hosted: Arc::clone(self),
            client,
            id,
            thread_id,
            events: received,
        };
        if let Some(name) = name {
            thread
                .client
                .request(
                    "thread/name/set",
                    json!({ "threadId": thread.id, "name": name }),
                )
                .await
                .context("name the Codex thread")?;
        }
        Ok(thread)
    }
}

/// What the server reads besides its host's configuration. It reloads its
/// configuration from its home for its own account requests, such as the
/// lookup of the workspace a ChatGPT sign-in routes to: they go to the
/// ChatGPT backend the threads use, never to Codex's default one.
fn server_overrides(config: &Config) -> codex_utils_cli::CliConfigOverrides {
    codex_utils_cli::CliConfigOverrides {
        raw_overrides: vec![format!(
            "chatgpt_base_url={}",
            Value::String(config.chatgpt_base_url.clone())
        )],
    }
}

/// Why a server is not started when atomic cannot tell whether a stale
/// socket is at `socket`.
fn stale_socket_unseen(e: std::io::Error, socket: &Path) -> anyhow::Error {
    anyhow::Error::new(e).context(format!("look for a stale socket at {}", socket.display()))
}

/// A fresh, unguessable key for one pending thread.
fn thread_key() -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("draw a thread key: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// The authentication a server uses, as each thread's did before: the
/// developer's own ChatGPT sign-in, kept apart from every project (see
/// `crate::signin`), and never a key from the environment.
async fn server_auth(
    endpoint: &ModelEndpoint,
    config: &Config,
) -> anyhow::Result<Arc<AuthManager>> {
    Ok(match &endpoint.sign_in {
        Some(sign_in) => Arc::new(
            AuthManager::new(
                sign_in.auth_home().to_path_buf(),
                /*enable_codex_api_key_env*/ false,
                sign_in.store(),
                config.auth_config().effective_chatgpt_workspaces(),
                Some(config.chatgpt_base_url.clone()),
                sign_in.keyring_kind(),
                config.auth_route_config(),
            )
            .await,
        ),
        None => AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ false).await?,
    })
}

/// One running thread on a hosted server, with atomic's own connection to
/// it. Dropping it stops listening: the server unloads the thread once no
/// client is subscribed to it.
pub(super) struct HostedThread {
    hosted: Arc<Hosted>,
    client: Client,
    /// The thread's id, as the protocol spells it.
    pub(super) id: String,
    thread_id: ThreadId,
    events: mpsc::UnboundedReceiver<Event>,
}

impl HostedThread {
    /// The thread's next event.
    pub(super) async fn next_event(&mut self) -> anyhow::Result<Event> {
        self.events
            .recv()
            .await
            .context("the app-server stopped sending the thread's events")
    }

    /// Wait until the thread is idle, as `thread/read` reports it, so the
    /// next `turn/start` starts a turn rather than steering one that is
    /// still settling. Gives up after `patience`.
    pub(super) async fn await_idle(&self, patience: Duration) -> anyhow::Result<()> {
        let until = std::time::Instant::now() + patience;
        loop {
            let read = self
                .client
                .request("thread/read", json!({ "threadId": self.id }))
                .await
                .context("read the Codex thread")?;
            let status = &read["thread"]["status"]["type"];
            if status == "idle" {
                return Ok(());
            }
            if std::time::Instant::now() >= until {
                bail!("turn input was not submitted: NotIdle (the thread is {status})");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Start a turn; returns its id.
    pub(super) async fn start_turn(&self, spec: &TurnSpec) -> anyhow::Result<String> {
        let mut params = json!({
            "threadId": self.id,
            "input": [{ "type": "text", "text": spec.prompt }],
        });
        if let Some(schema) = &spec.output_schema {
            params["outputSchema"] = schema.clone();
        }
        let started = self
            .client
            .request("turn/start", params)
            .await
            .context("submit user input")?;
        started["turn"]["id"]
            .as_str()
            .map(str::to_owned)
            .context("turn/start answered with no turn id")
    }

    /// Ask the server to interrupt turn `turn`, or, when its id never came
    /// back, the thread's turn still in progress.
    pub(super) async fn interrupt(&self, turn: Option<&str>) -> anyhow::Result<()> {
        let turn = match turn {
            Some(turn) => turn.to_owned(),
            None => {
                let read = self
                    .client
                    .request(
                        "thread/read",
                        json!({ "threadId": self.id, "includeTurns": true }),
                    )
                    .await?;
                let running = read["thread"]["turns"].as_array().and_then(|turns| {
                    turns
                        .iter()
                        .rev()
                        .find(|t| t["status"] == "inProgress")
                        .and_then(|t| t["id"].as_str())
                        .map(str::to_owned)
                });
                match running {
                    Some(turn) => turn,
                    None => return Ok(()),
                }
            }
        };
        self.client
            .request(
                "turn/interrupt",
                json!({ "threadId": self.id, "turnId": turn }),
            )
            .await
            .map(|_| ())
    }
}

impl Drop for HostedThread {
    fn drop(&mut self) {
        self.hosted
            .host
            .threads
            .lock()
            .expect("hosted threads")
            .remove(&self.thread_id);
    }
}

type Socket = tokio_tungstenite::WebSocketStream<codex_uds::UnixStream>;
type Replies = Arc<Mutex<Option<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>>;

/// atomic's connection to a hosted server: JSON-RPC over WebSocket over the
/// Unix socket, as `codex --remote unix://…` speaks it. A task reads every
/// frame, so the server never waits on atomic to take its notifications;
/// it passes each reply to its request and drops the notifications, and
/// answers every request the server makes of atomic with a refusal.
struct Client {
    sink: Arc<tokio::sync::Mutex<SplitSink<Socket, Message>>>,
    replies: Replies,
    next: AtomicI64,
    reader: tokio::task::JoinHandle<()>,
}

impl Client {
    async fn connect(socket: &Path) -> anyhow::Result<Self> {
        let stream = codex_uds::UnixStream::connect(socket)
            .await
            .with_context(|| format!("connect to the app-server at {}", socket.display()))?;
        let (ws, _) = tokio_tungstenite::client_async("ws://localhost/rpc", stream)
            .await
            .context("open the app-server's WebSocket")?;
        let (sink, mut stream) = ws.split();
        let sink = Arc::new(tokio::sync::Mutex::new(sink));
        let replies: Replies = Arc::new(Mutex::new(Some(HashMap::new())));
        let reader = tokio::spawn({
            let sink = Arc::clone(&sink);
            let replies = Arc::clone(&replies);
            async move {
                while let Some(Ok(frame)) = stream.next().await {
                    let Message::Text(text) = frame else { continue };
                    let Ok(message) = serde_json::from_str::<Value>(&text) else {
                        continue;
                    };
                    match (message.get("id"), message.get("method")) {
                        (Some(id), None) => {
                            let Some(id) = id.as_i64() else { continue };
                            let reply = match message.get("error") {
                                Some(error) => Err(error.to_string()),
                                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                            };
                            let waiting = replies
                                .lock()
                                .expect("app-server replies")
                                .as_mut()
                                .and_then(|r| r.remove(&id));
                            if let Some(waiting) = waiting {
                                let _ = waiting.send(reply);
                            }
                        }
                        (Some(id), Some(_)) => {
                            let refusal = json!({
                                "id": id,
                                "error": {
                                    "code": -32000,
                                    "message": "atomic answers no request from the app-server"
                                }
                            });
                            let _ = sink
                                .lock()
                                .await
                                .send(Message::Text(refusal.to_string().into()))
                                .await;
                        }
                        // A notification: nothing atomic keeps depends on it.
                        _ => {}
                    }
                }
                // Closed: every request still waiting fails.
                replies.lock().expect("app-server replies").take();
            }
        });
        let client = Self {
            sink,
            replies,
            next: AtomicI64::new(1),
            reader,
        };
        client
            .request(
                "initialize",
                json!({
                    "clientInfo": { "name": "atomic", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": true }
                }),
            )
            .await
            .context("initialize atomic's app-server connection")?;
        client.notify("initialized").await?;
        Ok(client)
    }

    async fn notify(&self, method: &str) -> anyhow::Result<()> {
        let message = json!({ "method": method });
        self.sink
            .lock()
            .await
            .send(Message::Text(message.to_string().into()))
            .await
            .with_context(|| format!("send {method} to the app-server"))
    }

    /// Send one request and wait for its reply.
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        match self.replies.lock().expect("app-server replies").as_mut() {
            Some(replies) => replies.insert(id, tx),
            None => bail!("the app-server closed atomic's connection before {method}"),
        };
        let message = json!({ "id": id, "method": method, "params": params });
        let sent = self
            .sink
            .lock()
            .await
            .send(Message::Text(message.to_string().into()))
            .await;
        if let Err(e) = sent {
            if let Some(replies) = self.replies.lock().expect("app-server replies").as_mut() {
                replies.remove(&id);
            }
            return Err(anyhow::Error::new(e).context(format!("send {method} to the app-server")));
        }
        match tokio::time::timeout(REQUEST_PATIENCE, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            // A server's error can echo what it was sent.
            Ok(Ok(Err(error))) => {
                bail!("{method} failed: {}", crate::redact::excerpt(&error, 4096))
            }
            Ok(Err(_)) => bail!("the app-server closed atomic's connection during {method}"),
            Err(_) => {
                if let Some(replies) = self.replies.lock().expect("app-server replies").as_mut() {
                    replies.remove(&id);
                }
                bail!("the app-server did not answer {method} within {REQUEST_PATIENCE:?}")
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
        // Closing the socket unsubscribes atomic from its threads.
        if let Ok(mut sink) = self.sink.try_lock() {
            let _ = sink.close().now_or_never();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{FakeModel, Reply};

    #[derive(Debug)]
    struct OneTool;

    impl NativeToolHost for OneTool {
        fn specs(&self) -> Vec<NativeToolSpec> {
            vec![NativeToolSpec {
                name: "graph_ping",
                description: "Answer pong.",
                parameters: json!({"type": "object", "properties": {}}),
                external_context: false,
            }]
        }

        fn call<'a>(
            &'a self,
            _name: &'a str,
            _arguments: Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + 'a>>
        {
            Box::pin(async { Ok(json!("pong")) })
        }
    }

    fn scratch(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "atomic-app-server-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    /// A thread gets the native tools registered for it and no other
    /// thread's: a thread another client starts on the same server, or one
    /// whose id cannot be read, gets none.
    #[test]
    fn a_thread_is_given_only_its_own_native_tools() {
        let threads: Threads = Arc::new(Mutex::new(HashMap::new()));
        let atom = ThreadId::new();
        let other = ThreadId::new();
        let (events, _received) = mpsc::unbounded_channel();
        threads.lock().expect("threads").insert(
            atom,
            ThreadHooks {
                events,
                tools: Some(Arc::new(
                    native_tool_contributor(Arc::new(OneTool)).expect("tools"),
                )),
            },
        );
        let tools = ThreadTools(Arc::clone(&threads));
        let session = codex_extension_api::ExtensionData::new("session");
        let names = |level: String| -> Vec<String> {
            tools
                .tools(&session, &codex_extension_api::ExtensionData::new(level))
                .iter()
                .map(|t| t.tool_name().name)
                .collect()
        };
        assert_eq!(names(atom.to_string()), vec!["graph_ping".to_owned()]);
        assert_eq!(names(other.to_string()), Vec::<String>::new());
        assert_eq!(names("not a thread id".to_owned()), Vec::<String>::new());
    }

    /// A hosted server for a fresh Codex home, on `model`.
    async fn hosted(home: &Path, model: &FakeModel) -> Arc<Hosted> {
        let endpoint = ModelEndpoint {
            base_url: model.base_url(),
            model: "synthetic".into(),
            api_key_env: None,
            sign_in: None,
        };
        let paths = CodexPaths::without_helpers();
        let config = new_config(&endpoint, home, home, paths.0.clone())
            .await
            .expect("a thread's configuration");
        Hosted::for_plan(ServerPlan {
            paths: &paths,
            codex_home: home,
            records: None,
            endpoint: &endpoint,
            config: &config,
            instructions: Arc::new(NoHostInstructions),
            socket_dir: home,
        })
        .await
        .expect("a hosted app-server")
    }

    /// A Codex home atomic cannot search starts no server: an error looking
    /// for a stale socket there is not taken for "nothing is there".
    #[cfg(unix)]
    #[test]
    fn a_codex_home_atomic_cannot_search_starts_no_server() {
        use std::os::unix::fs::PermissionsExt;
        crate::testing::on_codex_runtime(async {
            let home = scratch("unsearchable");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let endpoint = ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            };
            let paths = CodexPaths::without_helpers();
            let config = new_config(&endpoint, &home, &home, paths.0.clone())
                .await
                .expect("a thread's configuration");
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o000))
                .expect("make the home unsearchable");
            let started = Hosted::for_plan(ServerPlan {
                paths: &paths,
                codex_home: &home,
                records: None,
                endpoint: &endpoint,
                config: &config,
                instructions: Arc::new(NoHostInstructions),
                socket_dir: &home,
            })
            .await;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755))
                .expect("restore the home");
            let Err(refused) = started else {
                panic!("a server started in a home atomic cannot search");
            };
            assert!(
                format!("{refused:#}").contains("look for a stale socket"),
                "{refused:#}"
            );
            assert_eq!(
                refused
                    .root_cause()
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(std::io::ErrorKind::PermissionDenied),
                "{refused:#}"
            );
        });
    }

    /// atomic reaches its server by the real socket, not through the link
    /// advertised for other clients: with that link gone, or pointed
    /// elsewhere, atomic's threads still start on its own server.
    #[test]
    fn atomic_reaches_its_server_by_the_real_socket_not_the_advertised_link() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("real-socket");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let advertised: Vec<PathBuf> = std::fs::read_dir(&home)
                .expect("the home")
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("app-server-") && n.ends_with(".sock"))
                })
                .collect();
            assert_eq!(advertised.len(), 1, "{advertised:?}");
            std::fs::remove_file(&advertised[0]).expect("remove the advertised link");
            let endpoint = ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            };
            let config = new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0)
                .await
                .expect("a thread's configuration");
            let thread = hosted
                .start_thread(config, None, None)
                .await
                .expect("a thread on atomic's own server");
            assert!(!thread.id.is_empty());
        });
    }

    /// A `thread/start` that names atomic's key but no thread waiting under
    /// it is refused: the server never starts a thread on its own
    /// configuration in place of the one atomic built.
    #[test]
    fn a_thread_start_naming_no_waiting_thread_is_refused() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("unknown-key");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let client = Client::connect(&hosted.socket).await.expect("a client");
            let refused = client
                .request(
                    "thread/start",
                    json!({ "config": { THREAD_KEY: "0123456789abcdef" } }),
                )
                .await
                .expect_err("a key no thread waits under");
            assert!(
                format!("{refused:#}").contains(NO_WAITING_THREAD),
                "{refused:#}"
            );
            let loaded = client
                .request("thread/loaded/list", json!({}))
                .await
                .expect("loaded threads");
            assert_eq!(loaded["data"], json!([]), "no thread was started");
        });
    }

    /// An atom's thread is a named thread on the hosted server: another
    /// client reads it by its id, under its step and run, and Codex's
    /// terminal client would list it, since `thread/list`'s default sources
    /// include it.
    #[test]
    fn an_atom_thread_is_named_and_listed_on_the_hosted_server() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("named");
            let model = FakeModel::start(vec![Reply::Text("pong".into())])
                .await
                .expect("fake model");
            let endpoint = ModelEndpoint {
                base_url: model.base_url(),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            };
            let (answer, report) = converse_async(
                &CodexPaths::without_helpers(),
                &home,
                &home,
                &endpoint,
                &Metering::none(),
                &StateGuard::NoProjectState,
                &TurnSpec {
                    prompt: "ping".into(),
                    thread_name: Some("implement · item-42".into()),
                    ..TurnSpec::default()
                },
                |_| std::future::ready(None),
            )
            .await
            .expect("one turn");
            assert_eq!(answer, "pong");
            let hosted = hosted(&home, &model).await;
            let client = Client::connect(&hosted.socket).await.expect("a client");
            let read = client
                .request("thread/read", json!({ "threadId": report.thread_id }))
                .await
                .expect("the thread, read by another client");
            assert_eq!(read["thread"]["name"], json!("implement · item-42"));
            let listed = client
                .request("thread/list", json!({}))
                .await
                .expect("the thread list");
            let ids: Vec<&str> = listed["data"]
                .as_array()
                .expect("a list")
                .iter()
                .filter_map(|t| t["id"].as_str())
                .collect();
            assert!(
                ids.contains(&report.thread_id.as_str()),
                "{} is not in {ids:?}",
                report.thread_id
            );
        });
    }
}
