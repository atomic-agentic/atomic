// SPDX-License-Identifier: Apache-2.0

//! Atoms as threads on Codex's app-server, hosted in atomic's own process.
//!
//! An ordinary hosted app-server uses Codex's own entry point on a Unix socket
//! in the project's private Codex records (or, with no project state, in the
//! Codex home). A stock `codex --remote` attached to the same socket sees the
//! same threads. The retained renderer spike starts an embedded connector
//! without a listener. The process that holds
//! the project's execution lock also names its server by the project's own
//! link, [`APP_SERVER_LINK`], where such a client finds it. An attended
//! thread's command and file-change approvals are left to such a client: the
//! server takes the first answer, and atomic's own connection gives none.
//! atomic first decides, as host, each approval an atom's thread waits on: it
//! refuses every file change, one whose call asks to leave or widen the
//! sandbox, and anything it cannot tell is within it, before any client is
//! asked, and takes from a client only an approval of that one command, a
//! refusal or a cancellation (see [`AtomHost`]); the assumptions that rests on are listed
//! at [`atom_decision`], to re-check on every Codex bump. A thread is started
//! with `thread/start`, named for its step and run with `thread/name/set`,
//! and each turn sent with `turn/start` and the atom's output schema.
//!
//! What the server would otherwise decide for itself, atomic decides as its
//! host ([`AtomHost`], through Codex's `AppServerHost`): each thread's whole
//! configuration (built as [`super::converse_async`] builds it), the
//! extension registry (no host skills and no tools), the global
//! instructions (none), the authentication and the environments commands
//! run in. An atom's atomic tools reach its thread from atomic's `atomic`
//! MCP server (see [`super::atomic_mcp`]), which the thread's configuration
//! names with a token of the thread's own. The thread's events reach the turn that
//! waits on them in-process, from the host's own observer, never from the
//! server's notifications, which a busy server may drop or a slow client
//! miss. Every fact atomic keeps comes from those events or from a request's
//! reply.

use super::atomic_mcp::{AtomicMcp, Binding};
use super::*;
use crate::codex::locked_permissions;
#[cfg(all(unix, feature = "cold-retry-spike"))]
use crate::usage::TurnDispatchGrant;
use codex_app_server::{
    AppServerExit, AppServerHost, AppServerHostHandle, AppServerRuntimeOptions, AppServerTransport,
    PluginStartupTasks, RemoteControlStartupMode, ThreadApproval,
};
#[cfg(all(unix, feature = "cold-retry-spike"))]
use codex_app_server::{HostForkedThread, HostRecordedFork, HostRecordedForkGrant};
#[cfg(all(unix, feature = "cold-retry-spike"))]
use codex_app_server::{ManagedLocalConnector, ManagedLocalOperationGrant, ManagedLocalRequest};
use codex_app_server_protocol::ThreadStartParams;
#[cfg(all(unix, feature = "cold-retry-spike"))]
use codex_app_server_protocol::{ClientRequest, JSONRPCMessage, RequestId};
#[cfg(all(unix, feature = "cold-retry-spike"))]
use codex_core_api::StartThreadOptions;
use codex_core_api::{CodexThread, Op};
use codex_extension_api::{ExtensionEventSink, ExtensionRegistry, ExtensionRegistryBuilder};
use codex_protocol::ThreadId;
use codex_protocol::approvals::ExecApprovalKind;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::{EventMsg, ReviewDecision};
use futures_util::stream::{SplitSink, StreamExt};
use futures_util::{FutureExt, SinkExt};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, Weak};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// The key, in a `thread/start` request's `config`, that names the
/// configuration atomic built for the thread.
const THREAD_KEY: &str = "atomic.thread";

/// Why a `thread/start` that names atomic's key is refused when no thread
/// waits under the key it names.
const NO_WAITING_THREAD: &str = "atomic has no thread waiting under that key";

#[cfg(test)]
tokio::task_local! {
    /// Hold this test's start after registration, before the server can take the key.
    static PENDING_START_INSERTED: Arc<tokio::sync::Notify>;
}

#[cfg(all(test, unix, feature = "cold-retry-spike"))]
#[derive(Default)]
struct TurnStartTraffic {
    sent: usize,
    discarded: Option<(Value, Value)>,
}

#[cfg(all(test, unix, feature = "cold-retry-spike"))]
tokio::task_local! {
    /// The fixture measures submissions across both the old and new sockets.
    static TURN_START_TRAFFIC: Mutex<TurnStartTraffic>;
    static FIXTURE_TURN: ();
}

/// How long the server has to start listening.
const START_PATIENCE: Duration = Duration::from_secs(60);

/// How long a request waits for its reply.
const REQUEST_PATIENCE: Duration = Duration::from_secs(120);

/// How long atomic looks, on a connection made again, for the turn a
/// `turn/start` whose answer was lost started. The server answers every
/// request a connection sent before it closes it, so a turn that started is
/// there by the time a new connection is.
const RESYNC_PATIENCE: Duration = Duration::from_secs(5);

/// How long a thread atomic stops after a failed or cut-off turn has to shut
/// down: it may still be at work, and must make no further model call.
pub(super) const STOP_PATIENCE: Duration = Duration::from_secs(10);

/// How long a thread whose turn answered has to shut down. Its work is done
/// and its answer good, so a slow machine is given longer before the step
/// fails, and a correct answer is not spent again.
pub(super) const STOP_PATIENCE_ANSWERED: Duration = Duration::from_secs(60);

/// How long, once a thread has shut down, atomic waits for the server to
/// pass on the rest of its events, up to the last one it sends.
const STOP_EVENTS_PATIENCE: Duration = Duration::from_secs(1);

/// Whether the hosted server writes logs of its own: its standard-error
/// printer, its log database and its feedback buffer. It does not: what it
/// would log is outside atomic's redaction and its `--json` output.
/// `scripts/controls/hosted-server-logs.row` switches this off.
const SERVER_LOGS: bool = false;

/// Why a turn ends when the thread's server stops under it.
const SERVER_STOPPED: &str = "Codex's app-server stopped while the turn ran";

/// Why a turn ends when its thread stops under it.
const THREAD_STOPPED: &str = "the Codex thread stopped while the turn ran";

/// One app-server for one Codex home and sign-in, on a runtime of its own
/// ([`ServerRuntime`]), with every task it spawns. It stops when atomic
/// stops it ([`stop_servers`], at atomic's own shutdown), or when the
/// runtime that started it ends, as a test's does; it has no signal
/// handlers of its own, so atomic keeps its own handling of SIGINT, SIGTERM
/// and SIGHUP.
pub(super) struct Hosted {
    transport: HostedTransport,
    host: Arc<AtomHost>,
    server: tokio::task::JoinHandle<std::io::Result<AppServerExit>>,
    runtime: Arc<ServerRuntime>,
    /// atomic's `atomic` MCP server for this server's threads, started with
    /// it, on the same runtime, or why it did not start: then only a thread
    /// given atomic tools fails, and the server is not tried again while
    /// this one runs.
    atomic_mcp: Result<Arc<AtomicMcp>, String>,
}

enum HostedTransport {
    Socket {
        /// The real socket, in Codex's own socket directory.
        socket: PathBuf,
        /// Where this socket is advertised by its own name.
        advertised: PathBuf,
    },
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    Managed(ManagedLocalConnector),
}

/// Which server a turn uses: its Codex home, and the sign-in's own home
/// when it has one, since one server has one authentication.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Hosting {
    Memory,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    Retained,
}

type ServerKey = (PathBuf, Option<PathBuf>, Hosting);

fn server_key(codex_home: &Path, endpoint: &ModelEndpoint, hosting: Hosting) -> ServerKey {
    (
        codex_home.to_owned(),
        endpoint
            .sign_in
            .as_ref()
            .map(|s| s.auth_home().to_path_buf()),
        hosting,
    )
}

static SERVERS: Mutex<Option<HashMap<ServerKey, Arc<Hosted>>>> = Mutex::new(None);

/// The runtime one hosted server runs on, and nothing else: a thread of
/// its own runs it until the server is stopped, then shuts it down, which
/// ends every task the server spawned (its listener, its connections, its
/// threads' work), however long they would otherwise run.
struct ServerRuntime {
    handle: tokio::runtime::Handle,
    /// Asks the runtime's thread to shut the runtime down. Dropped unsent,
    /// it asks the same.
    stop: Mutex<Option<oneshot::Sender<()>>>,
    /// The runtime's thread, which ends once the runtime is shut down.
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ServerRuntime {
    /// A new runtime, on a thread named for server `n`.
    async fn start(n: u64) -> anyhow::Result<Arc<Self>> {
        let (handle_tx, handle_rx) = oneshot::channel();
        let (stop, stopped) = oneshot::channel::<()>();
        // Codex's own entry point gives its futures this much stack.
        const STACK: usize = 16 * 1024 * 1024;
        let thread = std::thread::Builder::new()
            .name(format!("codex-app-server-{n}"))
            .stack_size(STACK)
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .thread_name(format!("codex-app-server-{n}"))
                    .thread_stack_size(STACK)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = handle_tx.send(Err(e));
                        return;
                    }
                };
                if handle_tx.send(Ok(runtime.handle().clone())).is_err() {
                    return;
                }
                // Sent or dropped, either way the server is to stop.
                let _ = runtime.block_on(stopped);
                runtime.shutdown_timeout(STOP_PATIENCE);
            })
            .context("start the app-server's runtime")?;
        let handle = handle_rx
            .await
            .context("the app-server's runtime did not start")?
            .context("build the app-server's runtime")?;
        Ok(Arc::new(Self {
            handle,
            stop: Mutex::new(Some(stop)),
            thread: Mutex::new(Some(thread)),
        }))
    }

    /// Ask the runtime to shut down, without waiting for it.
    fn request_stop(&self) {
        // `scripts/controls/hosted-runtime-stopped.row` switches this off.
        let stop = self.stop.lock().expect("server stop").take();
        if let Some(stop) = stop {
            let _ = stop.send(());
        }
    }

    /// Shut it down and wait, at most `patience`, for its thread to end:
    /// whether it did. Nothing is left waiting on the thread when it does
    /// not, so a runtime this is called on can still shut down.
    async fn stop(&self, patience: Duration) -> bool {
        self.request_stop();
        let until = tokio::time::Instant::now() + patience;
        loop {
            {
                let mut thread = self.thread.lock().expect("server thread");
                match thread.as_ref() {
                    // Joined already, by an earlier stop.
                    None => return true,
                    Some(running) if running.is_finished() => {
                        return thread.take().is_some_and(|ended| ended.join().is_ok());
                    }
                    Some(_) => {}
                }
            }
            if tokio::time::Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Asks a server's runtime to stop when it is dropped: held by a task on
/// the runtime that started the server, so that the server ends with that
/// runtime, as it did when it ran there.
struct StopWith(Arc<ServerRuntime>);

impl Drop for StopWith {
    fn drop(&mut self) {
        self.0.request_stop();
    }
}

/// Stop every app-server this process hosts, each with every task it
/// spawned, giving each `patience`, and remove its socket and the links
/// that name it: its own, `app-server-<pid>-<n>.sock`, and the project's
/// [`APP_SERVER_LINK`] where it names that server. For atomic's own
/// shutdown, once its steps have stopped; a turn that starts later starts a
/// server again. Returns how many did not stop within `patience`.
pub async fn stop_servers(patience: Duration) -> usize {
    let servers: Vec<Arc<Hosted>> = SERVERS
        .lock()
        .expect("hosted servers")
        .as_mut()
        .map(|servers| servers.drain().map(|(_, server)| server).collect())
        .unwrap_or_default();
    let mut late = 0;
    for server in servers {
        if !server.stop(patience).await {
            late += 1;
        }
    }
    late
}

/// Held, for one key, while its server is looked up and, if need be,
/// started: two turns never start two servers for one home, and a start
/// for one home never waits on another's.
static STARTING: Mutex<Option<HashMap<ServerKey, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

/// Servers started by this process, so each has a socket of its own.
static STARTED: AtomicU64 = AtomicU64::new(0);

/// How the name of each server's socket starts: `app-server-<pid>-<n>.sock`.
/// On Windows, in a directory of servers' sockets alone, it is
/// `<pid>-<n>.sock`: there the socket's whole path must fit in
/// `WINDOWS_SOCKET_PATH_MAX` bytes.
const SOCKET_PREFIX: &str = if cfg!(windows) { "" } else { "app-server-" };

/// The directory, in [`ServerPlan::windows_sockets_in`], of servers' sockets
/// on Windows.
#[cfg(windows)]
const WINDOWS_SOCKET_DIR: &str = "app-server";

/// The longest path, in bytes, at which Windows binds a Unix socket: its
/// `sun_path` holds 108, the last of them the terminating nul.
#[cfg(windows)]
const WINDOWS_SOCKET_PATH_MAX: usize = 107;

/// The directory of servers' sockets in `within`, on Windows, made as
/// Codex's app-server requires the directory it listens in to be there:
/// owned by the current user, with a DACL protected from inheritance whose
/// one entry grants that user, and that user alone, full access, inherited
/// by everything made in it (Codex's own `prepare_private_socket_directory`
/// makes it so). No sandboxed command can open it: Codex runs one as
/// another user or with a restricted token, neither of which that entry
/// admits. A directory already there with any other owner or ACL is
/// refused, as Codex refuses it, and never repaired: a changed DACL does not
/// take back a handle another user already holds.
#[cfg(windows)]
async fn windows_socket_dir(within: &Path) -> anyhow::Result<PathBuf> {
    let dir = within.join(WINDOWS_SOCKET_DIR);
    codex_uds::prepare_private_socket_directory(&dir)
        .await
        .with_context(|| {
            format!(
                "make {} private to the current user for the app-server's socket: a directory \
                 already there must be owned by this user, with a protected DACL whose one entry \
                 grants this user alone full access; remove it, and atomic makes it so",
                dir.display()
            )
        })?;
    Ok(dir)
}

/// Refuse, on Windows, a socket whose path is longer than Windows binds one
/// at, measured as Codex binds it: below the canonical path of its
/// directory's parent, which carries the extended-length prefix.
#[cfg(windows)]
fn windows_socket_fits(socket: &Path) -> anyhow::Result<()> {
    let (Some(dir), Some(name)) = (socket.parent(), socket.file_name()) else {
        bail!(
            "the app-server's socket {} has no directory",
            socket.display()
        );
    };
    let (Some(parent), Some(dir_name)) = (dir.parent(), dir.file_name()) else {
        bail!(
            "the app-server's socket directory {} has no parent",
            dir.display()
        );
    };
    let bound = std::fs::canonicalize(parent)
        .with_context(|| format!("resolve {}", parent.display()))?
        .join(dir_name)
        .join(name);
    let Some(text) = bound.to_str() else {
        bail!(
            "the app-server's socket path {} is not UTF-8, which Windows needs of a Unix socket's \
             path",
            bound.display()
        );
    };
    if text.len() > WINDOWS_SOCKET_PATH_MAX {
        bail!(
            "the app-server's socket would be at {text}, {} bytes, and Windows binds a Unix \
             socket only at a path of at most {WINDOWS_SOCKET_PATH_MAX}: give atomic a home \
             with a shorter path (ATOMIC_HOME)",
            text.len()
        );
    }
    Ok(())
}

/// The name of the link, in a project's state directory, at which the
/// app-server of the process executing the project's runs is reached, the
/// same name whichever process that is: `codex --remote
/// unix://<state>/app-server.sock`. Only the holder of the project's
/// execution lock writes it, and whoever takes the lock removes the one an
/// earlier holder left. On Linux and macOS only.
pub const APP_SERVER_LINK: &str = "app-server.sock";

/// The state directories in which this process keeps [`APP_SERVER_LINK`],
/// with the server it names there once it has one.
static ADVERTISED: Mutex<Option<HashMap<PathBuf, Option<Weak<Hosted>>>>> = Mutex::new(None);

/// Keep [`APP_SERVER_LINK`] in `state_dir` from now on, naming the first
/// server this process starts there and, should that one stop, the next.
/// Called by the holder of the project's execution lock, and only by it.
pub fn advertise_app_server(state_dir: &Path) {
    if !cfg!(unix) {
        return;
    }
    ADVERTISED
        .lock()
        .expect("advertised servers")
        .get_or_insert_with(HashMap::new)
        .entry(state_dir.to_owned())
        .or_insert(None);
}

/// Whether an app-server answers at `socket`, a link or the socket itself:
/// a whole handshake, as a stock client makes one, within `patience`.
pub async fn app_server_answers(socket: &Path, patience: Duration) -> anyhow::Result<()> {
    match tokio::time::timeout(patience, Client::connect(socket, Answers::Refuse)).await {
        Ok(connected) => connected.map(drop),
        Err(_) => bail!(
            "the app-server at {} did not answer within {patience:?}",
            socket.display()
        ),
    }
}

/// Whether `initialized`, the answer to `initialize`, is Codex's
/// app-server's: a user agent and a Codex home, both non-empty text.
fn is_app_server_greeting(initialized: &Value) -> bool {
    let text = |key: &str| initialized[key].as_str().is_some_and(|s| !s.is_empty());
    // `scripts/controls/app-server-identified.row` switches this off.
    text("userAgent") && text("codexHome")
}

/// Name `hosted` by [`APP_SERVER_LINK`] in `dir`, if this process keeps the
/// link there and no running server of its own has it yet. A link that
/// cannot be made is said and left: it is how other clients find the
/// server, and atomic's own never uses it.
fn publish(dir: &Path, hosted: &Arc<Hosted>) {
    let Some((socket, _)) = hosted.socket_paths() else {
        return;
    };
    let mut advertised = ADVERTISED.lock().expect("advertised servers");
    // `scripts/controls/app-server-link-holder.row` switches this off.
    let Some(named) = advertised.get_or_insert_with(HashMap::new).get_mut(dir) else {
        return;
    };
    let running = named
        .as_ref()
        .and_then(Weak::upgrade)
        .is_some_and(|h| h.running());
    if running {
        return;
    }
    match link_as(dir, socket) {
        Ok(()) => *named = Some(Arc::downgrade(hosted)),
        Err(e) => crate::log_line!(
            "atomic: warning: cannot name the app-server {} in {}: {e}; other clients find it only \
             by its own name",
            APP_SERVER_LINK,
            dir.display()
        ),
    }
}

/// Make `dir/app-server.sock` a link to `socket`, in place of whatever link
/// was there: a new link renamed over it, so a client never finds none.
#[cfg(unix)]
fn link_as(dir: &Path, socket: &Path) -> std::io::Result<()> {
    let partial = dir.join(format!(".{APP_SERVER_LINK}.{}.partial", std::process::id()));
    match std::fs::remove_file(&partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    std::os::unix::fs::symlink(socket, &partial)?;
    std::fs::rename(&partial, dir.join(APP_SERVER_LINK)).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// Elsewhere the socket is no link, and none is made.
#[cfg(not(unix))]
fn link_as(_dir: &Path, _socket: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the app-server is named only on Linux and macOS",
    ))
}

/// Why `thread/fork`, and `thread/resume` of a thread that is not running,
/// are refused on atomic's server.
const RELOAD_REFUSED: &str = "atomic builds the configuration of every thread on its app-server \
     itself: no thread is forked here, and one that is not running is not loaded again; start a \
     new one";

/// Why a thread another client starts on atomic's server, without atomic's
/// key, is refused.
const KEYLESS_REFUSED: &str =
    "atomic refuses a thread another client starts on its app-server here";

/// What atomic builds a session's configuration from: a thread another
/// client starts on the server without atomic's key, such as the person's
/// own session in Codex's terminal client, or one a stock `codex --remote`
/// starts.
pub(super) struct SessionPlan {
    paths: CodexPaths,
    codex_home: PathBuf,
    /// Where Codex keeps what it records of threads (see [`ServerPlan`]).
    records: Option<PathBuf>,
    endpoint: ModelEndpoint,
    guard: StateGuard,
    /// The project's root: a session works there, or in a directory inside it.
    project: PathBuf,
    /// What every backend of the project denies its commands, as atoms'
    /// workspaces deny it (the scratch roots); one that is surely gone is
    /// left out when each session starts.
    denied: Vec<PathBuf>,
    /// Each session's own temporary directory, kept while the server runs.
    temps: Mutex<Vec<TurnTemp>>,
}

/// How a thread another client starts is configured.
pub(super) enum Sessions {
    /// atomic builds its configuration as it builds an atom's ([`session_config`]).
    Built(Box<SessionPlan>),
    /// The server's own, as for a thread of a server with no project state,
    /// whose atom threads are denied nothing either.
    Derived,
    /// It is refused, for this reason.
    Refused(String),
}

/// How the server for `plan` configures threads other clients start.
fn sessions(plan: &ServerPlan<'_>) -> Sessions {
    let StateGuard::Deny(_) = plan.guard else {
        return Sessions::Derived;
    };
    if cfg!(windows) {
        return Sessions::Refused(
            "on Windows atomic cannot deny it what atoms' commands are denied".into(),
        );
    }
    let Some(project) = plan.project else {
        return Sessions::Refused(
            "this app-server was started knowing no project directory for a session to work \
             in"
            .into(),
        );
    };
    Sessions::Built(Box::new(SessionPlan {
        paths: plan.paths.clone(),
        codex_home: plan.codex_home.to_owned(),
        records: plan.records.map(Path::to_owned),
        endpoint: plan.endpoint.clone(),
        guard: plan.guard.clone(),
        project: project.to_owned(),
        denied: plan.denied.to_vec(),
        temps: Mutex::new(Vec::new()),
    }))
}

/// The directory a session works in: the one its `thread/start` names, when
/// that resolves to a directory inside the project, else the project's root.
/// Only a directory that is not there falls back to the root: one atomic
/// cannot resolve for any other reason (permission denied, a loop of links)
/// refuses the session, and so does a project root it cannot resolve.
fn session_dir(project: &Path, asked: Option<&str>) -> anyhow::Result<PathBuf> {
    // `scripts/controls/session-root-resolved.row` switches this off.
    let root = std::fs::canonicalize(project)
        .with_context(|| format!("resolve the project's root {}", project.display()))?;
    let Some(asked) = asked.map(Path::new).filter(|p| p.is_absolute()) else {
        return Ok(root);
    };
    let directory = std::fs::canonicalize(asked).and_then(|dir| {
        // `scripts/controls/session-dir-in-project.row` switches this off.
        if !dir.starts_with(&root) {
            return Ok(None);
        }
        let metadata = std::fs::metadata(&dir)?;
        Ok(metadata.is_dir().then_some(dir))
    });
    match directory {
        Ok(dir) => Ok(dir.unwrap_or(root)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(root),
        // `scripts/controls/session-dir-unresolved.row` switches this off.
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "resolve the session's directory {}",
            asked.display()
        ))),
    }
}

/// The feature Codex's terminal client names the hidden thread it starts to
/// give a session a title.
const TITLE_FEATURE: &str = "thread_title";

/// Why that thread is refused: its turn would be a model call on the
/// project's endpoint that no budget or usage record counts. The thread then
/// has no name, and the client shows its first prompt in its place. The
/// client asks again with every prompt while the thread has none, each time
/// a `thread/start` refused before any model is called.
pub const TITLE_REFUSED: &str = "atomic does not run Codex's title generation: its turn would be \
     a model call that no budget or usage record of atomic's counts";

/// The feature Codex's terminal client names the hidden thread it starts to
/// recap a session, automatically (after a while away, then every few
/// turns) or for `/recap`. At Codex's pinned revision nothing else starts a
/// thread with it.
const RECAP_FEATURE: &str = "system";

/// Why that thread is refused, as [`TITLE_REFUSED`]'s is: the client then
/// reports, for `/recap`, that it could not make one.
pub const RECAP_REFUSED: &str = "atomic does not run Codex's session recaps: their turns would be \
     model calls that no budget or usage record of atomic's counts";

/// The configuration of a thread another client starts, built by atomic as
/// it builds an atom's (see `converse_async`), every time one starts, from
/// the same inputs: atomic decides the session's policy, and takes from the
/// request only what cannot widen it.
///
/// - Its commands run under workspace-write on its directory ([`session_dir`])
///   and a temporary directory of its own, with the network restricted (no
///   sockets), and everything atoms' commands are denied denied:
///   [`permission_profile_with`] under the project's guard, which refuses a
///   writable root a denial could be moved out of or a link a command could
///   point, and the project's scratch roots as atoms' workspaces deny them.
/// - It asks the person for approvals (`on-request`); with denials in its
///   sandbox, Codex never offers to run a refused command outside it.
/// - Its commands get atomic's command environment (`HOME` that does not
///   exist, no login shell, no snapshot).
/// - From the request: the model (the project's when it names none), and its
///   reasoning effort, service tier, personality, base and developer
///   instructions and whether it is ephemeral. A request naming a model
///   provider other than the project's endpoint is refused.
/// - The hidden threads Codex's terminal client starts on its own, to title
///   a session ([`TITLE_REFUSED`]) or recap it ([`RECAP_REFUSED`]), are
///   refused, so those model calls are never made. This refuses the
///   client's own calls; it is no budget for the person's turns, which are
///   not metered.
async fn session_config(plan: &SessionPlan, params: &ThreadStartParams) -> anyhow::Result<Config> {
    use crate::typed::Sandbox;
    let feature = match &params.thread_source {
        Some(codex_app_server_protocol::ThreadSource::Feature(feature)) => feature.as_str(),
        _ => "",
    };
    // `scripts/controls/session-title-refused.row` and
    // `scripts/controls/session-title-call-made.row` switch this off.
    if feature == TITLE_FEATURE {
        bail!(TITLE_REFUSED);
    }
    // `scripts/controls/session-recap-refused.row` and
    // `scripts/controls/session-recap-call-made.row` switch this off.
    if feature == RECAP_FEATURE {
        bail!(RECAP_REFUSED);
    }
    if let Some(provider) = params.model_provider.as_deref()
        && provider != ENDPOINT_PROVIDER_ID
    {
        bail!(
            "its sessions run on the project's model endpoint ({ENDPOINT_PROVIDER_ID}), not on \
             {provider:?}"
        );
    }
    let cwd = session_dir(&plan.project, params.cwd.as_deref())?;
    // `scripts/controls/session-scratch-made.row` switches this off.
    let denied: Vec<PathBuf> = make_denied(&plan.denied)?;
    #[cfg(not(windows))]
    refuse_denied_without_helper(&plan.paths, &denied, cfg!(target_os = "macos"))?;
    shell_home_absent().map_err(|why| anyhow::Error::new(HomeThere(why)))?;
    let mut endpoint = plan.endpoint.clone();
    if let Some(model) = &params.model {
        endpoint.model = model.clone();
    }
    let mut config = new_config(&endpoint, &plan.codex_home, &cwd, plan.paths.0.clone()).await?;
    if let Some(records) = &plan.records {
        config.sqlite = SqliteConfig::from_sqlite_home_with_nfs_enforcement(
            AbsolutePathBuf::from_absolute_path(records)
                .context("resolve the Codex records' directory")?,
            /*enforce_delete_on_nfs*/ false,
        );
        config.log_dir = records.join("log");
    }
    config.developer_instructions = params.developer_instructions.clone();
    config.base_instructions = params.base_instructions.clone();
    config.personality = params.personality;
    if let Some(tier) = &params.service_tier {
        config.service_tier = tier.clone();
    }
    if let Some(effort) = params
        .config
        .as_ref()
        .and_then(|c| c.get("model_reasoning_effort"))
    {
        config.model_reasoning_effort = Some(
            serde_json::from_value(effort.clone())
                .with_context(|| format!("read the reasoning effort {effort}"))?,
        );
    }
    config.ephemeral = params.ephemeral.unwrap_or(false);
    let writable = vec![cwd.clone()];
    // `scripts/controls/session-denials.row` switches this off.
    let denying = &plan.guard;
    let profile = deny_also(
        permission_profile_with(
            Sandbox::WorkspaceWrite,
            denying,
            &plan.codex_home,
            Some(&cwd),
            &writable,
            &denied,
        )?,
        &denied,
    )?;
    // `scripts/controls/session-asks.row` switches this off.
    config.permissions = locked_permissions(AskForApproval::OnRequest, profile)?;
    refuse_uncovered_store(Sandbox::WorkspaceWrite, &plan.guard, &writable)?;
    let temp = TurnTemp::create(&plan.guard)?;
    let mut env = BTreeMap::new();
    if crate::codex::walks_places_again()
        && let Some(places) = places_text(&plan.guard)?
    {
        env.insert(PLACES.to_owned(), places);
    }
    // As an atom's turn: on Linux its own directory reaches its commands as
    // their TMPDIR through atomic's sandbox helper, beside the backend's
    // shared one in which Codex's sandbox keeps its registry of mount points.
    match std::env::var_os("TMPDIR").filter(|_| cfg!(target_os = "linux")) {
        Some(shared) => {
            env.insert(
                "TMPDIR".to_owned(),
                Path::new(&shared).display().to_string(),
            );
            env.insert(TURN_TMPDIR.to_owned(), temp.0.display().to_string());
        }
        None => {
            env.insert("TMPDIR".to_owned(), temp.0.display().to_string());
        }
    }
    let mut roots = vec![config.cwd.clone()];
    let temp_root = AbsolutePathBuf::from_absolute_path(&temp.0)
        .with_context(|| format!("resolve the writable root {}", temp.0.display()))?;
    roots.push(temp_root);
    config.permissions.set_workspace_roots(roots.clone());
    config.workspace_roots = roots;
    config.workspace_roots_explicit = true;
    config.permissions.shell_environment_policy = command_environment(&env);
    config.permissions.allow_login_shell = false;
    config
        .features
        .set_enabled(Feature::ShellSnapshot, false)
        .context("turn shell snapshots off")?;
    // Nothing denied would leave the session reading what atoms may not.
    if !config
        .permissions
        .file_system_sandbox_policy()
        .has_denied_read_restrictions()
    {
        bail!("its sandbox would deny nothing");
    }
    plan.temps
        .lock()
        .expect("session temporary directories")
        .push(temp);
    Ok(config)
}

/// Why a request that moves a thread's environments is refused.
const ENVIRONMENT_KEPT: &str = "atomic keeps every thread on its app-server where it started";

/// Where a thread works as it starts.
struct Placed {
    cwd: AbsolutePathBuf,
    environments: Vec<codex_protocol::protocol::TurnEnvironmentSelection>,
}

/// Whether every one of `asked` resolves to the same directory as one of
/// `had`; one that cannot be resolved does not.
fn roots_within(asked: &[Option<AbsolutePathBuf>], had: &[Option<AbsolutePathBuf>]) -> bool {
    let real = |root: &Option<AbsolutePathBuf>| {
        root.as_ref()
            .and_then(|root| std::fs::canonicalize(root.as_path()).ok())
    };
    let had: Vec<PathBuf> = had.iter().filter_map(real).collect();
    asked
        .iter()
        .all(|root| real(root).is_some_and(|root| had.contains(&root)))
}

/// Why a request that names `cwd` and `environments` would move a thread
/// placed as `placed`; `None` when it stays where it is: the same working
/// directory, and each environment one it started with, in the same
/// directory, with workspace roots among those it had. A directory that
/// cannot be resolved is a move.
fn moved(
    placed: &Placed,
    cwd: Option<&AbsolutePathBuf>,
    environments: &[codex_protocol::protocol::TurnEnvironmentRequest],
) -> Option<String> {
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    // `scripts/controls/environment-cwd-kept.row` switches this off.
    if let Some(cwd) = cwd
        && !same(cwd.as_path(), placed.cwd.as_path())
    {
        return Some(format!("it started in {}", placed.cwd.display()));
    }
    for request in environments {
        let Some(kept) = placed
            .environments
            .iter()
            .find(|kept| kept.environment_id == request.environment_id)
        else {
            return Some(format!(
                "it started with no environment {}",
                request.environment_id
            ));
        };
        let in_place = match (request.cwd.to_abs_path().ok(), kept.cwd.to_abs_path().ok()) {
            (Some(asked), Some(kept)) => same(asked.as_path(), kept.as_path()),
            _ => false,
        };
        let asked: Vec<_> = request
            .workspace_roots
            .iter()
            .map(|root| root.to_abs_path().ok())
            .collect();
        let had: Vec<_> = kept
            .workspace_roots
            .iter()
            .map(|root| root.to_abs_path().ok())
            .collect();
        // `scripts/controls/environment-roots-kept.row` switches this off.
        let roots_kept = roots_within(&asked, &had);
        if !in_place || !roots_kept {
            return Some(format!(
                "its environment {} started where it is",
                request.environment_id
            ));
        }
    }
    None
}

/// What one thread's turns hear, and what atomic decides of its approvals,
/// while it runs.
struct ThreadHooks {
    /// Where the thread's events go, to the turn that waits on them; `None`
    /// for a session, whose turns no one in atomic waits on.
    events: Option<mpsc::UnboundedSender<Event>>,
    /// Whether a person on a client may answer the thread's approvals.
    attended: bool,
    /// Each tool call the model has made in the thread's current turn, by
    /// its call id, and whether it asks for more than the thread's sandbox
    /// (see [`record_call`]).
    calls: HashMap<String, bool>,
    /// The directories the thread's sandbox lets it write, resolved: an
    /// approved file change may touch nothing outside them.
    roots: Vec<PathBuf>,
}

type Threads = Arc<Mutex<HashMap<ThreadId, ThreadHooks>>>;

/// Why an approval of an atom's thread is refused before anyone is asked:
/// the call asks to leave the thread's sandbox, or for more than it.
const PAST_THE_SANDBOX: &str = "atomic does not let an approval take an atom's command or file \
     change out of its sandbox, or give it more than its sandbox allows";

/// Why every file change an attended atom's turn asks to make is refused.
const NO_FILE_CHANGES: &str = "atomic does not put an atom's file changes to a person yet: an \
     attended atom's approvals cover commands only, so make the change with a command";

/// Why an approval of an unattended atom's thread is refused.
const NOBODY_ASKED: &str = "this atom is unattended: nobody is asked to approve its commands";

/// Why a client's decision on an atom's approval is refused: it would let
/// later commands run unasked, or keep a rule.
const ONLY_THIS_ONCE: &str = "atomic accepts only an approval of this one command or change, a \
     refusal or a cancellation for an atom's thread; nothing that lets later ones run unasked";

/// What atomic decides, before any client is asked, for an approval an
/// atom's thread with `hooks` waits on: a refusal, unless the thread is
/// attended and the approval is of a command atomic saw the model ask for
/// and saw ask for nothing past the sandbox, which is put to a person
/// (`None`). Every file change, network access, extra permissions, a kind
/// of approval other than a command's, a call atomic never saw, and a call
/// id the model used twice, are refused (see [`within_the_sandbox`] for the
/// file changes it would refuse once file changes are put to people).
///
/// This trusts that every approval Codex asks names the call the model made
/// by its call id, and that each call reaches the host as a raw response
/// item before its approval does. Calls nested under a parent's id (Codex's
/// zsh-fork subcommands, code mode) are off for atom threads at the pinned
/// revision; re-check both, and the list of override arguments in
/// [`asks_past_the_sandbox`], on every Codex bump.
fn atom_decision(hooks: &ThreadHooks, approval: ThreadApproval<'_>) -> Option<ReviewDecision> {
    // `scripts/controls/unattended-approvals-refused.row` switches this off.
    if !hooks.attended {
        return Some(ReviewDecision::denied(NOBODY_ASKED));
    }
    // Codex applies an approved patch itself, outside the sandbox, after
    // the approval: a command of the same turn could by then have turned a
    // directory the change names into a link out. Until the patch is applied
    // in the sandbox, or checked again as it is applied, no file change of an
    // atom's is put to a person; the check of its paths below is the second
    // layer for when it is.
    // `scripts/controls/attended-file-changes-refused.row` switches this off.
    if matches!(approval, ThreadApproval::FileChange(_)) {
        return Some(ReviewDecision::denied(NO_FILE_CHANGES));
    }
    within_the_sandbox(hooks, approval)
}

/// What atomic decides for an approval of an attended atom's thread that
/// it does not refuse outright: a refusal unless atomic saw the model make
/// the call and ask for nothing past the sandbox, and, for a file change,
/// every path it touches lies inside the thread's writable directories.
fn within_the_sandbox(hooks: &ThreadHooks, approval: ThreadApproval<'_>) -> Option<ReviewDecision> {
    // `scripts/controls/attended-kind-refused.row`,
    // `scripts/controls/attended-network-refused.row`,
    // `scripts/controls/attended-permissions-refused.row` and
    // `scripts/controls/attended-root-refused.row` switch these off.
    let (call_id, refused) = match approval {
        ThreadApproval::Command(event) => (
            &event.call_id,
            [
                !matches!(event.kind, ExecApprovalKind::Command),
                event.network_approval_context.is_some(),
                event.additional_permissions.is_some(),
            ],
        ),
        ThreadApproval::FileChange(event) => (
            &event.call_id,
            [
                event.grant_root.is_some(),
                changes_outside(&event.changes, &hooks.roots),
                false,
            ],
        ),
    };
    let beyond = refused.contains(&true);
    // `scripts/controls/attended-past-sandbox-refused.row` switches this off.
    let within = !beyond && hooks.calls.get(call_id) == Some(&false);
    if within {
        None
    } else {
        Some(ReviewDecision::denied(PAST_THE_SANDBOX))
    }
}

/// Record that the model made the call `call_id`, asking past the sandbox
/// or not: a call id seen twice is past it, whatever either call asked, and
/// one marked past stays past, so no second call under the same id gets an
/// approval its first could not.
fn record_call(calls: &mut HashMap<String, bool>, call_id: String, past: bool) {
    match calls.entry(call_id) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(past);
        }
        // `scripts/controls/call-id-seen-twice.row` switches this off.
        std::collections::hash_map::Entry::Occupied(entry) => *entry.into_mut() = true,
    }
}

/// Whether any path a file change touches, a moved file's destination
/// included, lies outside every one of `roots`, the thread's writable
/// directories, resolved. A path that cannot be resolved is outside.
fn changes_outside(
    changes: &HashMap<PathBuf, codex_protocol::protocol::FileChange>,
    roots: &[PathBuf],
) -> bool {
    use codex_protocol::protocol::FileChange;
    let within = |path: &Path| {
        resolved(path).is_some_and(|path| roots.iter().any(|root| path.starts_with(root)))
    };
    changes.iter().any(|(path, change)| {
        // `scripts/controls/file-change-move-roots.row` switches this off.
        let moved = match change {
            FileChange::Update {
                move_path: Some(to),
                ..
            } => !within(to),
            _ => false,
        };
        // `scripts/controls/file-change-roots.row` switches this off.
        let outside = !within(path);
        moved || outside
    })
}

/// `path` as the sandbox resolves it: its nearest existing ancestor with
/// every link followed, and the rest of it appended. `None` for a relative
/// path, a rest that names `.` or `..`, or an ancestor that cannot be read
/// or resolved for any reason but that it is not there.
fn resolved(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                rest.push(existing.file_name()?.to_owned());
                existing = existing.parent()?;
            }
            Err(_) => return None,
        }
    }
    let mut real = std::fs::canonicalize(existing).ok()?;
    for part in rest.into_iter().rev() {
        if part == "." || part == ".." {
            return None;
        }
        real.push(part);
    }
    Some(real)
}

/// Whether the arguments of a tool call ask for more than its thread's
/// sandbox: a sandbox override other than `use_default`, extra
/// permissions, a rule to keep, or anything atomic cannot read. Only plain
/// arguments that ask for none of these are within it.
fn asks_past_the_sandbox(arguments: &str) -> bool {
    let Ok(Value::Object(arguments)) = serde_json::from_str::<Value>(arguments) else {
        return true;
    };
    let overrides = match arguments.get("sandbox_permissions") {
        None => false,
        Some(Value::String(s)) => s != "use_default",
        Some(_) => true,
    };
    overrides
        || [
            "additional_permissions",
            "prefix_rule",
            "with_escalated_permissions",
        ]
        .iter()
        .any(|key| arguments.contains_key(*key))
}

/// The tool call `item` is, by its call id, and whether it asks for more
/// than its thread's sandbox; `None` for an item that calls no tool.
fn tool_call(item: &ResponseItem) -> Option<(String, bool)> {
    match item {
        ResponseItem::FunctionCall {
            call_id,
            arguments,
            encrypted_function_args,
            ..
        } => {
            // `scripts/controls/tool-call-encrypted.row` switches this off.
            let unreadable = encrypted_function_args.is_some();
            Some((
                call_id.clone(),
                unreadable || asks_past_the_sandbox(arguments),
            ))
        }
        // A free-form call, such as a patch, and a local shell call carry no
        // sandbox override.
        ResponseItem::CustomToolCall { call_id, .. } => Some((call_id.clone(), false)),
        ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        } => Some((call_id.clone(), false)),
        _ => None,
    }
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
type ManagedRequests = Arc<Mutex<HashMap<(u64, i64), (ClientRequest, ManagedGrant)>>>;

// The first request may return before it enqueues. Only a proven-unsent
// request can carry this still-unused grant to a replacement connection.
#[cfg(all(unix, feature = "cold-retry-spike"))]
type ManagedGrant = Arc<Mutex<Option<ManagedPermit>>>;

#[cfg(all(unix, feature = "cold-retry-spike"))]
enum ManagedPermit {
    ThreadLifecycle,
    Turn(TurnDispatchGrant),
    #[cfg(test)]
    FixtureInput,
}

// An unhandled request loses its permit when its caller times out, is cancelled,
// or learns that the connection has closed.
#[cfg(all(unix, feature = "cold-retry-spike"))]
struct PendingManagedRequest {
    request: (u64, i64),
    requests: ManagedRequests,
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
impl Drop for PendingManagedRequest {
    fn drop(&mut self) {
        self.requests
            .lock()
            .expect("managed Codex requests")
            .remove(&self.request);
    }
}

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
    /// The threads the server has started, as it hands them over, so that
    /// atomic can interrupt and shut down its own.
    started: Mutex<HashMap<ThreadId, Weak<CodexThread>>>,
    /// Every atom's thread this server has run, running or stopped, whose
    /// approvals are atomic's to decide.
    atoms: Mutex<std::collections::HashSet<ThreadId>>,
    /// Where each thread the server started works, as it started: its
    /// working directory and its environments, which no later request moves
    /// (see [`AppServerHost::thread_environment_refused`]).
    placed: Mutex<HashMap<ThreadId, Placed>>,
    /// How a thread another client starts, without atomic's key, is
    /// configured.
    sessions: Sessions,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    recorded_fork: Option<Mutex<Option<HostRecordedFork>>>,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    managed_requests: ManagedRequests,
    /// The threads a test lets be forked, which atomic otherwise refuses
    /// (see `thread_reload_refused`).
    #[cfg(test)]
    forkable: Mutex<std::collections::HashSet<ThreadId>>,
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
impl AtomHost {
    fn take_managed_request(
        &self,
        request: &ManagedLocalRequest<'_>,
    ) -> Result<ManagedPermit, String> {
        let RequestId::Integer(id) = request.request.id() else {
            return Err("the retained Codex request has no Atomic request ID".into());
        };
        let pending = self
            .managed_requests
            .lock()
            .expect("managed Codex requests")
            .remove(&(request.connection_id, *id));
        let Some((expected, permit)) = pending else {
            return Err("the retained Codex request has no Atomic grant".into());
        };
        if &expected != request.request {
            return Err("the retained Codex request differs from its Atomic grant".into());
        }
        let grant = permit.lock().expect("managed Codex grant").take();
        grant.ok_or_else(|| "the retained Codex grant was already consumed".into())
    }
}

impl AppServerHost for AtomHost {
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn prepare_managed_local_turn_start<'a>(
        &'a self,
        request: ManagedLocalRequest<'a>,
    ) -> futures_util::future::BoxFuture<'a, Result<ManagedLocalOperationGrant, String>> {
        Box::pin(async move {
            if !matches!(request.request, ClientRequest::TurnStart { .. }) {
                return Err("the retained Codex turn grant requires turn/start".into());
            }
            let grant: ManagedLocalOperationGrant = match self.take_managed_request(&request)? {
                ManagedPermit::Turn(check) => Box::new(|| {
                    Box::pin(async move { check().await.map_err(|error| error.to_string()) })
                }),
                #[cfg(test)]
                ManagedPermit::FixtureInput => Box::new(|| Box::pin(async { Ok(()) })),
                _ => return Err("the retained Codex turn has no dispatch grant".into()),
            };
            Ok(grant)
        })
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn authorize_managed_local_request<'a>(
        &'a self,
        request: ManagedLocalRequest<'a>,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let permit = self.take_managed_request(&request)?;
            match (request.request, permit) {
                (
                    ClientRequest::ThreadStart { .. } | ClientRequest::ThreadSetName { .. },
                    ManagedPermit::ThreadLifecycle,
                ) => Ok(()),
                #[cfg(test)]
                (ClientRequest::TurnSteer { .. }, ManagedPermit::FixtureInput) => Ok(()),
                _ => Err("the retained Codex method is outside its Atomic grant".into()),
            }
        })
    }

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
        // No extension gives a thread tools or context: an atom's atomic
        // tools come from the `atomic` MCP server its configuration names.
        // The one entry answers the question Codex asks before it searches
        // the checkout for `.agents/skills` (see [`ATOMIC_NEEDS_HOST_SKILLS`]).
        let mut extensions = ExtensionRegistryBuilder::<Config>::with_event_sink(event_sink);
        extensions.skill_invocation_contributor(Arc::new(NoSkillCatalog));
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
            // A thread some other client starts, such as the person's own
            // session, atomic configures as it configures an atom's, every
            // time one starts; refused where it cannot.
            (None, _) => {
                return Box::pin(async move {
                    match &self.sessions {
                        Sessions::Built(plan) => Some(
                            session_config(plan, params)
                                .await
                                .map_err(|e| format!("{KEYLESS_REFUSED}: {e:#}")),
                        ),
                        Sessions::Derived => None,
                        // `scripts/controls/keyless-thread-refused.row` switches this off.
                        Sessions::Refused(why) => Some(Err(format!("{KEYLESS_REFUSED}: {why}"))),
                    }
                });
            }
            (Some(_), Some(config)) => Some(Ok(config)),
            // Never a thread on Codex's own configuration in its place.
            // `scripts/controls/hosted-thread-key.row` switches this off.
            (Some(_), None) => Some(Err(NO_WAITING_THREAD.to_owned())),
        };
        Box::pin(std::future::ready(answer))
    }

    fn thread_reload_refused(&self, thread_id: Option<ThreadId>) -> Option<String> {
        // A fork, or a reload of a thread that is not running, would run on
        // a configuration atomic did not build. Only a test lets a thread
        // through, to fork it at a recorded turn (see `tests::fork_at`).
        #[cfg(test)]
        {
            let mut forkable = self.forkable.lock().expect("forkable threads");
            if thread_id.is_some_and(|id| forkable.remove(&id)) {
                return None;
            }
        }
        #[cfg(not(test))]
        let _ = thread_id;
        // `scripts/controls/thread-reload-refused.row` switches this off.
        Some(RELOAD_REFUSED.to_owned())
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn on_recorded_fork_ready(&self, fork: HostRecordedFork) {
        if let Some(handle) = &self.recorded_fork {
            *handle.lock().expect("recorded fork handle") = Some(fork);
        }
    }

    fn on_thread_started(&self, thread_id: ThreadId, thread: &Arc<CodexThread>) {
        {
            let mut started = self.started.lock().expect("started threads");
            started.retain(|_, thread| thread.strong_count() > 0);
            started.insert(thread_id, Arc::downgrade(thread));
        }
        // Where it works now is where it stays. Read before the thread is
        // handed to any client: the server answers `thread/start` only once
        // this returns, so no request can move it first.
        // With none, nothing is placed, and every move is refused.
        if let Some(placed) = placed_now(thread) {
            self.placed
                .lock()
                .expect("placed threads")
                .insert(thread_id, placed);
        }
        // A session atomic configured has its approvals decided as an
        // attended atom's are: a person answers a command, never one that
        // asks past the sandbox, and no file change is put to anyone. An
        // atom's thread, handed over here before its turn knows it, is
        // given its own hooks as soon as it does.
        // `scripts/controls/session-approvals.row` switches this off.
        if matches!(self.sessions, Sessions::Built(_)) {
            self.atoms.lock().expect("atom threads").insert(thread_id);
            self.threads
                .lock()
                .expect("hosted threads")
                .entry(thread_id)
                .or_insert_with(|| ThreadHooks {
                    events: None,
                    attended: true,
                    calls: HashMap::new(),
                    roots: Vec::new(),
                });
        }
    }

    fn thread_environment_refused(
        &self,
        thread_id: ThreadId,
        cwd: Option<&AbsolutePathBuf>,
        environments: &[codex_protocol::protocol::TurnEnvironmentRequest],
    ) -> Option<String> {
        let placed = self.placed.lock().expect("placed threads");
        // `scripts/controls/environment-unplaced.row` switches this off.
        let Some(placed) = placed.get(&thread_id) else {
            return Some(format!(
                "{ENVIRONMENT_KEPT}: atomic does not know where this thread started"
            ));
        };
        moved(placed, cwd, environments).map(|why| format!("{ENVIRONMENT_KEPT}: {why}"))
    }

    fn installs_tracing(&self) -> bool {
        SERVER_LOGS
    }

    fn on_thread_event(&self, thread_id: ThreadId, event: &Event) {
        let mut threads = self.threads.lock().expect("hosted threads");
        if let Some(hooks) = threads.get_mut(&thread_id) {
            // What each call asks for, before any approval it needs is
            // asked: the server hears a call's item before it runs the call.
            match &event.msg {
                // A new turn's calls are its own: those of the last turn
                // need no approval any more.
                EventMsg::TurnStarted(_) => hooks.calls.clear(),
                EventMsg::RawResponseItem(raw) => {
                    if let Some((call_id, past)) = tool_call(&raw.item) {
                        record_call(&mut hooks.calls, call_id, past);
                    }
                }
                _ => {}
            }
            // A turn that stopped listening has nothing left to hear.
            if let Some(events) = &hooks.events {
                let _ = events.send(event.clone());
            }
        }
    }

    fn decide_approval(
        &self,
        thread_id: ThreadId,
        approval: ThreadApproval<'_>,
    ) -> Option<ReviewDecision> {
        let threads = self.threads.lock().expect("hosted threads");
        let Some(hooks) = threads.get(&thread_id) else {
            // A thread another client started is the server's to decide; an
            // atom's that has stopped is atomic's, and refused.
            return self
                .atoms
                .lock()
                .expect("atom threads")
                .contains(&thread_id)
                .then(|| ReviewDecision::denied(NOBODY_ASKED));
        };
        atom_decision(hooks, approval)
    }

    fn client_decision(&self, thread_id: ThreadId, decision: ReviewDecision) -> ReviewDecision {
        if !self
            .atoms
            .lock()
            .expect("atom threads")
            .contains(&thread_id)
        {
            return decision;
        }
        match decision {
            ReviewDecision::Approved | ReviewDecision::Denied { .. } | ReviewDecision::Abort => {
                decision
            }
            // `scripts/controls/attended-once-only.row` switches this off.
            _ => ReviewDecision::denied(ONLY_THIS_ONCE),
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
    /// Where threads' global instructions come from.
    pub(super) instructions: Arc<dyn UserInstructionsProvider>,
    /// Where the server's socket is advertised: the project's state
    /// directory, or, with no project state, the Codex home.
    pub(super) socket_dir: &'a Path,
    /// What atom threads' commands are denied, which a thread another
    /// client starts is denied too (see [`session_config`]).
    pub(super) guard: &'a StateGuard,
    /// The project's root, where such a thread works; `None` when the
    /// server is started for an atom's turn, and then such threads are
    /// refused.
    pub(super) project: Option<&'a Path>,
    /// What every backend of the project denies its commands.
    pub(super) denied: &'a [PathBuf],
    /// Where, on Windows, the server's socket is: in the directory
    /// `WINDOWS_SOCKET_DIR` here, the atomic home's private directory,
    /// which every project's commands are denied whole, or, with no project
    /// state, the Codex home (see `windows_socket_dir`).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(super) windows_sockets_in: &'a Path,
}

impl Hosted {
    pub(super) fn running_for(codex_home: &Path, endpoint: &ModelEndpoint) -> Option<Arc<Self>> {
        Self::running_for_key(&server_key(codex_home, endpoint, Hosting::Memory))
    }

    fn running_for_key(key: &ServerKey) -> Option<Arc<Self>> {
        SERVERS
            .lock()
            .expect("hosted servers")
            .as_ref()?
            .get(key)
            .filter(|server| server.running())
            .cloned()
    }

    fn socket_paths(&self) -> Option<(&Path, &Path)> {
        match &self.transport {
            HostedTransport::Socket { socket, advertised } => Some((socket, advertised)),
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            HostedTransport::Managed(_) => None,
        }
    }

    #[cfg(any(test, feature = "fake-model"))]
    fn socket(&self) -> &Path {
        self.socket_paths().expect("ordinary app-server socket").0
    }

    #[cfg(test)]
    fn advertised_socket(&self) -> &Path {
        self.socket_paths().expect("ordinary app-server socket").1
    }

    async fn connect(&self, answers: Answers) -> anyhow::Result<Client> {
        match &self.transport {
            HostedTransport::Socket { socket, .. } => Client::connect(socket, answers).await,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            HostedTransport::Managed(connector) => {
                Client::connect_managed(connector, Arc::clone(&self.host.managed_requests), answers)
                    .await
            }
        }
    }

    /// Read a recorded turn without following or loading the target thread.
    pub(super) async fn observe_turn(
        &self,
        thread_id: &str,
        input_id: &str,
    ) -> anyhow::Result<Option<HostedTurnObservation>> {
        ThreadId::from_string(thread_id).context("invalid recorded Codex thread id")?;
        if input_id.is_empty() {
            bail!("missing recorded Codex client input id");
        }
        tokio::time::timeout(RESYNC_PATIENCE, async {
            let client = self.connect(Answers::Refuse).await?;
            let read = client
                .request(
                    "thread/read",
                    json!({ "threadId": thread_id, "includeTurns": true }),
                )
                .await?;
            observed_turn(&read, thread_id, input_id)
        })
        .await
        .context("timed out inspecting the hosted Codex transcript")?
    }

    /// The running server for `plan`, started if there is none.
    pub(super) async fn for_plan(plan: ServerPlan<'_>) -> anyhow::Result<Arc<Self>> {
        Self::for_hosting(plan, Hosting::Memory).await
    }

    pub(super) async fn for_hosting(
        plan: ServerPlan<'_>,
        hosting: Hosting,
    ) -> anyhow::Result<Arc<Self>> {
        let identity = match hosting {
            Hosting::Memory => plan.codex_home,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            Hosting::Retained => plan.records.context("missing retained Codex records")?,
        };
        let key = server_key(identity, plan.endpoint, hosting);
        let starting = Arc::clone(
            STARTING
                .lock()
                .expect("hosted server starts")
                .get_or_insert_with(HashMap::new)
                .entry(key.clone())
                .or_default(),
        );
        let _starting = starting.lock().await;
        let running = Self::running_for_key(&key);
        if let Some(running) = running {
            if hosting == Hosting::Memory {
                publish(plan.socket_dir, &running);
            }
            return Ok(running);
        }
        let started = Self::start_on_own_runtime(&plan, hosting).await?;
        SERVERS
            .lock()
            .expect("hosted servers")
            .get_or_insert_with(HashMap::new)
            .insert(key, Arc::clone(&started));
        if hosting == Hosting::Memory {
            publish(plan.socket_dir, &started);
        }
        Ok(started)
    }

    /// A server for `plan`, started on a runtime of its own: everything it
    /// starts as it starts (its authentication, its environments, atomic's
    /// MCP server, the app-server itself) runs there, and stops with it. It
    /// stops, too, when the runtime this is called on ends.
    async fn start_on_own_runtime(
        plan: &ServerPlan<'_>,
        hosting: Hosting,
    ) -> anyhow::Result<Arc<Self>> {
        let n = STARTED.fetch_add(1, Ordering::Relaxed);
        let runtime = ServerRuntime::start(n).await?;
        let owned = OwnedPlan::of(plan);
        let on = Arc::clone(&runtime);
        let started = runtime
            .handle
            .spawn(async move { Self::start(&owned.plan(), hosting, n, on).await })
            .await;
        let started = match started {
            Ok(Ok(started)) => Arc::new(started),
            Ok(Err(e)) => {
                runtime.stop(STOP_PATIENCE).await;
                return Err(e);
            }
            Err(e) => {
                runtime.stop(STOP_PATIENCE).await;
                bail!("Codex's app-server did not start: {e}");
            }
        };
        let with = StopWith(Arc::clone(&runtime));
        tokio::spawn(async move {
            let _with = with;
            std::future::pending::<()>().await;
        });
        Ok(started)
    }

    /// Stop this server, with every task it spawned, giving it `patience`,
    /// and remove its socket and every link this process made to it:
    /// whether it stopped in time. What is removed is only what still names
    /// this server; whatever cannot be removed is said.
    async fn stop(&self, patience: Duration) -> bool {
        let stopped = self.runtime.stop(patience).await;
        // `scripts/controls/hosted-socket-removed.row` switches this off.
        self.forget_files();
        stopped
    }

    /// Remove the project links that name this server, its own link and
    /// its socket.
    fn forget_files(&self) {
        let Some((socket, _own_link)) = self.socket_paths() else {
            return;
        };
        {
            let mut advertised = ADVERTISED.lock().expect("advertised servers");
            for (dir, named) in advertised.iter_mut().flatten() {
                if named
                    .as_ref()
                    .is_some_and(|named| std::ptr::eq(named.as_ptr(), self))
                {
                    *named = None;
                    remove_link_to(&dir.join(APP_SERVER_LINK), socket);
                }
            }
        }
        #[cfg(unix)]
        remove_link_to(_own_link, socket);
        remove_socket(socket);
    }

    async fn prepare_socket(plan: &ServerPlan<'_>, n: u64) -> anyhow::Result<PathBuf> {
        // The socket's link sits in the project's state directory, which no
        // denial walks: the real socket it points at is in the directory
        // Codex's sandbox masks, and a denial of anything in there leaves
        // the sandbox unable to start. Every entry of the Codex home, and
        // every link in the private state, is denied as what it points at.
        // `scripts/controls/hosted-socket-place.row` switches this off.
        #[cfg(not(windows))]
        let socket_dir = plan.socket_dir;
        // On Windows the socket is no link: it is where it is advertised, in
        // a directory of servers' sockets that only this user can open.
        #[cfg(windows)]
        let socket_dir = &windows_socket_dir(plan.windows_sockets_in).await?;
        let socket = socket_dir.join(format!("{SOCKET_PREFIX}{}-{n}.sock", std::process::id()));
        #[cfg(windows)]
        windows_socket_fits(&socket)?;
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
        forget_dead_servers(socket_dir).await;
        Ok(socket)
    }

    async fn start(
        plan: &ServerPlan<'_>,
        hosting: Hosting,
        n: u64,
        runtime: Arc<ServerRuntime>,
    ) -> anyhow::Result<Self> {
        let home = plan.records.unwrap_or(plan.codex_home);
        let socket = match hosting {
            Hosting::Memory => Some(Self::prepare_socket(plan, n).await?),
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            Hosting::Retained => None,
        };
        // The server's own configuration, built for no thread: a thread
        // started without atomic's key, by another client, gets nothing of
        // an atom's settings.
        let mut config = new_config(plan.endpoint, home, home, plan.paths.0.clone()).await?;
        let loader_overrides = codex_config::LoaderOverrides::default();
        #[cfg(all(test, unix, feature = "cold-retry-spike"))]
        let loader_overrides = if let Some(root) = RESIDENCY_FIXTURE_ROOT.get() {
            // Supply Codex's trusted fixture policy to the synthesized host config.
            let managed_config = residency_fixture_home(root, hosting).join("managed_config.toml");
            let mut loader = codex_config::LoaderOverrides::with_managed_config_path_for_tests(
                managed_config.clone(),
            );
            loader.system_config_path = Some(managed_config.with_file_name("system.toml"));
            let resolved = codex_core::config::ConfigBuilder::default()
                .codex_home(home.to_path_buf())
                .loader_overrides(loader.clone())
                .without_project_context()
                .build()
                .await?;
            let requirement = &resolved.config_layer_stack.requirements().enforce_residency;
            let expected = match hosting {
                Hosting::Memory => Some(codex_config::ResidencyRequirement::Us),
                Hosting::Retained => None,
            };
            assert_eq!(resolved.enforce_residency.value(), expected);
            if expected.is_some() {
                assert!(matches!(
                    requirement.source.as_ref(),
                    Some(codex_config::RequirementSource::SystemRequirementsToml { file })
                        if file.as_path() == managed_config.with_file_name("requirements.toml").as_path()
                ));
            } else {
                assert!(requirement.source.is_none());
            }
            config.enforce_residency = resolved.enforce_residency;
            config.cli_auth_credentials_store_mode =
                codex_config::types::AuthCredentialsStoreMode::Ephemeral;
            loader
        } else {
            loader_overrides
        };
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
        // `scripts/controls/hosted-thread-store.row` switches this off.
        config.experimental_thread_store = in_memory_store(n);
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        if hosting == Hosting::Retained {
            config.experimental_thread_store = ThreadStoreConfig::Local;
        }
        // A test may keep a server's threads in Codex's local store instead,
        // on disk in the server's home, to fork them after the server is gone.
        #[cfg(test)]
        {
            let on_disk = ON_DISK
                .lock()
                .expect("homes kept on disk")
                .iter()
                .any(|kept| kept.as_path() == home);
            if on_disk {
                config.experimental_thread_store = ThreadStoreConfig::Local;
            }
        }
        let auth = server_auth(plan.endpoint, &config, hosting).await?;
        let local_runtime_paths = ExecServerRuntimeOptions::from_optional_paths(
            config.codex_self_exe.clone(),
            config.codex_linux_sandbox_exe.clone(),
        )?;
        let environments = Arc::new(local_environment(local_runtime_paths).await?);
        // Its MCP server, on this runtime, which the server runs on too: the
        // two stop together.
        let atomic_mcp = AtomicMcp::start().await.map_err(|e| format!("{e:#}"));
        let sessions = match hosting {
            Hosting::Memory => sessions(plan),
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            Hosting::Retained => Sessions::Refused("private retained renderer server".into()),
        };
        let host = Arc::new(AtomHost {
            config,
            auth,
            environments,
            instructions: Arc::clone(&plan.instructions),
            pending: Mutex::new(HashMap::new()),
            threads: Arc::new(Mutex::new(HashMap::new())),
            started: Mutex::new(HashMap::new()),
            atoms: Mutex::new(std::collections::HashSet::new()),
            placed: Mutex::new(HashMap::new()),
            sessions,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            recorded_fork: (hosting == Hosting::Retained).then(|| Mutex::new(None)),
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            managed_requests: Arc::default(),
            #[cfg(test)]
            forkable: Mutex::new(std::collections::HashSet::new()),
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
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        if hosting == Hosting::Retained {
            let (ready, connector) = oneshot::channel();
            let mut server = tokio::spawn(codex_app_server::run_main_with_managed_local_transport(
                plan.paths.0.clone(),
                server_overrides(&host.config),
                loader_overrides,
                /*strict_config*/ false,
                /*default_analytics_enabled*/ false,
                SessionSource::Cli,
                options,
                ready,
            ));
            let connector = tokio::select! {
                ready = tokio::time::timeout(START_PATIENCE, connector) => match ready {
                    Ok(Ok(connector)) => connector,
                    Ok(Err(_)) => {
                        let exit = (&mut server).await;
                        bail!("retained Codex app-server stopped before it registered: {exit:?}");
                    }
                    Err(_) => {
                        server.abort();
                        bail!("retained Codex app-server did not register within {START_PATIENCE:?}");
                    }
                },
                exit = &mut server => bail!("retained Codex app-server stopped before it registered: {exit:?}"),
            };
            return Ok(Self {
                transport: HostedTransport::Managed(connector),
                host,
                server,
                runtime,
                atomic_mcp,
            });
        }
        let socket = socket.expect("ordinary app-server socket");
        let transport = AppServerTransport::UnixSocket {
            socket_path: AbsolutePathBuf::from_absolute_path(&socket)
                .context("resolve the app-server socket")?,
        };
        let mut server = tokio::spawn(codex_app_server::run_main_with_transport_options(
            plan.paths.0.clone(),
            server_overrides(&host.config),
            loader_overrides,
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
            if Client::connect(&socket, Answers::Refuse).await.is_ok() {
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
        // On Windows the advertised path is the socket, which Windows's
        // `read_link` reads as a reparse point of a kind it does not know.
        // `scripts/controls/hosted-socket-real.row` switches this off.
        let advertised = socket.clone();
        #[cfg(unix)]
        let socket = match std::fs::read_link(&socket) {
            Ok(real) => socket.with_file_name(real),
            // Not a link: the socket itself.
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
            transport: HostedTransport::Socket { socket, advertised },
            host,
            server,
            runtime,
            atomic_mcp,
        })
    }

    /// Whether this server is the one the project's link in `dir` names
    /// (see [`APP_SERVER_LINK`]), so that a client attached there reaches
    /// its threads.
    pub(super) fn named_by_link(self: &Arc<Self>, dir: &Path) -> bool {
        let advertised = ADVERTISED.lock().expect("advertised servers");
        advertised
            .as_ref()
            .and_then(|a| a.get(dir))
            .and_then(Option::as_ref)
            .is_some_and(|named| Weak::ptr_eq(named, &Arc::downgrade(self)))
    }

    /// Whether the server, and its `atomic` MCP server, still run: one
    /// whose runtime has gone has neither.
    fn running(&self) -> bool {
        // `scripts/controls/hosted-mcp-gone.row` switches this off.
        !self.server.is_finished() && !self.atomic_mcp_stopped()
    }

    /// Whether the `atomic` MCP server started and has since stopped.
    fn atomic_mcp_stopped(&self) -> bool {
        match &self.atomic_mcp {
            Ok(mcp) => mcp.is_finished(),
            Err(_) => false,
        }
    }

    /// The authentication every thread of this server uses.
    pub(super) fn auth(&self) -> &Arc<AuthManager> {
        &self.host.auth
    }

    /// Bind a thread to `tools` on this server's `atomic` MCP server.
    pub(super) fn atomic_tools(&self, tools: Arc<dyn NativeToolHost>) -> anyhow::Result<Binding> {
        match &self.atomic_mcp {
            Ok(mcp) => mcp.bind(tools),
            Err(why) => bail!("atomic's MCP server did not start: {why}"),
        }
    }

    /// Start a thread with `config`, named `name`. `tools` is the binding
    /// its configuration's `atomic` MCP server names: it is kept for as
    /// long as the thread runs, and forgotten when it stops.
    pub(super) async fn start_thread(
        self: &Arc<Self>,
        config: Config,
        tools: Option<Binding>,
        name: Option<&str>,
        attended: bool,
        roots: &[PathBuf],
    ) -> anyhow::Result<HostedThread> {
        let key = thread_key()?;
        // Taken by the server, or, however this ends, never to be.
        let pending = Pending::insert(Arc::clone(&self.host), key.clone(), config);
        #[cfg(test)]
        if PENDING_START_INSERTED
            .try_with(|ready| ready.notify_one())
            .is_ok()
        {
            std::future::pending::<()>().await;
        }
        let answers = if attended {
            Answers::LeaveApprovals
        } else {
            Answers::Refuse
        };
        let client = self.connect(answers).await?;
        let started = client
            .request_thread_lifecycle(
                "thread/start",
                json!({ "config": { THREAD_KEY: key }, "ephemeral": false }),
            )
            .await;
        drop(pending);
        let started = started.context("start Codex thread")?;
        let id = started["thread"]["id"]
            .as_str()
            .context("thread/start answered with no thread id")?
            .to_owned();
        let mut thread = self.bind_thread(id, client, answers, tools, attended, roots)?;
        if let Some(name) = name {
            let named = thread
                .request(
                    "thread/name/set",
                    json!({ "threadId": thread.id, "name": name }),
                )
                .await
                .context("name the Codex thread");
            if let Err(e) = named {
                let _ = thread.stop(STOP_PATIENCE).await;
                return Err(e);
            }
        }
        Ok(thread)
    }

    /// Adopt a loaded thread the server has handed privately to this host.
    fn bind_thread(
        self: &Arc<Self>,
        id: String,
        client: Client,
        answers: Answers,
        tools: Option<Binding>,
        attended: bool,
        roots: &[PathBuf],
    ) -> anyhow::Result<HostedThread> {
        let thread_id =
            ThreadId::from_string(&id).context("the app-server returned a bad thread id")?;
        let codex_thread = self
            .host
            .started
            .lock()
            .expect("started threads")
            .remove(&thread_id)
            .and_then(|thread| thread.upgrade())
            .context("the app-server did not hand over the thread it started")?;
        let (events, received) = mpsc::unbounded_channel();
        self.host
            .atoms
            .lock()
            .expect("atom threads")
            .insert(thread_id);
        self.host.threads.lock().expect("hosted threads").insert(
            thread_id,
            ThreadHooks {
                events: Some(events),
                attended,
                calls: HashMap::new(),
                // A root that cannot be resolved lets nothing be written.
                roots: roots
                    .iter()
                    .filter_map(|root| std::fs::canonicalize(root).ok())
                    .collect(),
            },
        );
        // From here on, however this ends, the thread is stopped and its
        // hooks are removed.
        Ok(HostedThread {
            hosted: Arc::clone(self),
            client: tokio::sync::Mutex::new(client),
            answers,
            turns: Mutex::new(Vec::new()),
            reconnects: AtomicU64::new(0),
            id,
            thread_id,
            thread: codex_thread,
            events: received,
            stopped: false,
            attended,
            _tools: tools,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            _fork: None,
        })
    }

    /// Fork through one retained completed input on the server's private handle.
    /// The grant checks the graph again when Codex reaches the prepared fork.
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(super) async fn fork_recorded(
        self: &Arc<Self>,
        anchor: &crate::testing::RecordedForkAnchor,
        config: Config,
        tools: Option<Binding>,
        roots: &[PathBuf],
        authorize: impl FnOnce() -> crate::usage::MeterFuture<'static, ()> + Send + 'static,
    ) -> anyhow::Result<HostedThread> {
        let observation = self
            .observe_turn(&anchor.thread_id, &anchor.input_id)
            .await?
            .context("the retained checkpoint has no matching hosted input")?;
        if observation.turn_id != anchor.turn_id
            || observation.status != HostedTurnStatus::Completed
        {
            bail!("the retained checkpoint does not name the exact completed hosted turn");
        }
        let source =
            ThreadId::from_string(&anchor.thread_id).context("invalid checkpoint thread ID")?;
        let ready = self
            .host
            .recorded_fork
            .as_ref()
            .context("host does not retain threads")?;
        let fork = tokio::time::timeout(RESYNC_PATIENCE, async {
            loop {
                let ready = ready.lock().expect("recorded fork handle").clone();
                if let Some(fork) = ready {
                    return fork;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the private recorded-fork handle did not become ready")?;
        let expected = config.clone();
        let destination = expected.cwd.to_path_buf();
        let boundary = anchor.turn_id.clone();
        let grant: HostRecordedForkGrant = Box::new(move |target| {
            Box::pin(async move {
                if target.source != source
                    || target.completed_turn_id != boundary
                    || target.destination != destination
                {
                    return Err("Codex prepared a different source, checkpoint or worktree".into());
                }
                authorize().await.map_err(|error| error.to_string())
            })
        });
        let fork = tokio::time::timeout(
            REQUEST_PATIENCE,
            fork.fork_through_completed_turn_authorized(
                source,
                anchor.turn_id.clone(),
                StartThreadOptions::new(config),
                grant,
            ),
        )
        .await
        .context("the private hosted fork did not finish")??;
        let id = fork.thread.thread_id;
        anyhow::ensure!(id != source, "the retained fork reused its source thread");
        let loaded = fork.thread.thread.config().await;
        anyhow::ensure!(
            loaded.cwd == expected.cwd
                && loaded.model == expected.model
                && loaded.model_provider_id == expected.model_provider_id
                && loaded.developer_instructions == expected.developer_instructions
                && loaded.permissions.approval_policy.value()
                    == expected.permissions.approval_policy.value()
                && loaded.permissions.file_system_sandbox_policy()
                    == expected.permissions.file_system_sandbox_policy()
                && loaded.permissions.network_sandbox_policy()
                    == expected.permissions.network_sandbox_policy()
                && loaded.permissions.allow_login_shell == expected.permissions.allow_login_shell,
            "the retained fork did not preserve the host's runtime policy"
        );
        let answers = Answers::Refuse;
        let client = self.connect(answers).await?;
        let mut thread = self.bind_thread(id.to_string(), client, answers, tools, false, roots)?;
        thread._fork = Some(fork);
        // Capture the inherited prefix before any new input can be sent. A lost
        // turn/start reply is reconciled against turns added after this prefix.
        let read = thread
            .request(
                "thread/read",
                json!({ "threadId": thread.id, "includeTurns": true }),
            )
            .await
            .context("read the retained fork's inherited turns")?;
        let inherited = read["thread"]["turns"]
            .as_array()
            .context("the retained fork did not report its turns")?
            .iter()
            .map(|turn| {
                turn["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .context("an inherited Codex turn has no ID")
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        anyhow::ensure!(
            read["thread"]["id"] == thread.id && inherited.last() == Some(&anchor.turn_id),
            "the retained fork does not end at its completed checkpoint"
        );
        *thread.turns.get_mut().expect("thread turns") = inherited;
        Ok(thread)
    }
}

/// How long a thread no client follows stays loaded once idle: long enough
/// for atomic, whose connection closed, to follow it again (see
/// [`HostedThread::request`]). atomic stops its threads itself; this only
/// bounds how long one it lost track of outlives it.
const UNFOLLOWED_GRACE: Duration = Duration::from_secs(30);

/// `config` for an atom's thread kept on the server, under a name for its
/// step and run, so another client of the server lists and reads it, and
/// so atomic can follow it again when its own connection closes; unloaded
/// [`UNFOLLOWED_GRACE`] after no client follows it.
pub(super) fn kept_for_clients(config: &mut Config) {
    config.ephemeral = false;
    // `scripts/controls/hosted-unfollowed-grace.row` switches this off.
    config.thread_unload_delay = UNFOLLOWED_GRACE;
}

fn is_client_input(item: &Value, input_id: &str) -> bool {
    item["type"] == "userMessage" && item["clientId"] == input_id
}

fn observed_turn(
    read: &Value,
    thread_id: &str,
    input_id: &str,
) -> anyhow::Result<Option<HostedTurnObservation>> {
    let thread = &read["thread"];
    if thread["id"] != thread_id {
        bail!("Codex reported a different thread for the recorded input");
    }
    let turns = thread["turns"]
        .as_array()
        .context("Codex did not report the thread's turns")?;
    let mut found = None;
    for turn in turns {
        let items = turn["items"]
            .as_array()
            .context("Codex did not report the turn's items")?;
        let matches = items
            .iter()
            .filter(|item| is_client_input(item, input_id))
            .count();
        if matches == 0 {
            continue;
        }
        if matches != 1 || found.is_some() {
            bail!("more than one hosted Codex message matches the recorded input");
        }
        let turn_id = turn["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("the matching Codex turn has no id")?;
        let status = serde_json::from_value::<HostedTurnStatus>(turn["status"].clone())
            .context("the matching Codex turn has an unknown status")?;
        found = Some(HostedTurnObservation {
            thread_id: thread_id.to_owned(),
            input_id: input_id.to_owned(),
            turn_id: turn_id.to_owned(),
            status,
        });
    }
    Ok(found)
}

#[cfg(test)]
#[test]
fn a_hosted_observation_requires_one_exact_client_input() {
    let user = json!({ "type": "userMessage", "clientId": "original" });
    let mut read = json!({"thread": {"id": "thread", "turns": [
        {"id": "different", "status": "completed", "items":[{"type": "agentMessage", "clientId": "original"}]},
        {"id": "matched", "status": "interrupted", "items": [user]},
    ]}});
    let observation = observed_turn(&read, "thread", "original")
        .expect("read the matching turn")
        .expect("find the input");
    assert_eq!(observation.turn_id, "matched");
    assert_eq!(observation.status, HostedTurnStatus::Interrupted);
    assert!(
        observed_turn(&read, "thread", "missing")
            .expect("scan for missing input")
            .is_none()
    );
    assert_eq!(
        observed_turn(&read, "other", "original")
            .expect_err("different thread")
            .to_string(),
        "Codex reported a different thread for the recorded input"
    );
    read["thread"]["turns"][0]["items"][0] = user;
    assert_eq!(
        observed_turn(&read, "thread", "original")
            .expect_err("ambiguous input")
            .to_string(),
        "more than one hosted Codex message matches the recorded input"
    );
    read["thread"]["turns"][0]["items"] = json!([]);
    read["thread"]["turns"][1]["status"] = json!("new-status");
    assert_eq!(
        observed_turn(&read, "thread", "original")
            .expect_err("unknown status")
            .to_string(),
        "the matching Codex turn has an unknown status"
    );
}

/// A configuration waiting under its key for the `thread/start` that names
/// it, removed when this is dropped, whether the start was answered, failed
/// or was abandoned.
struct Pending {
    host: Arc<AtomHost>,
    key: String,
}

impl Pending {
    fn insert(host: Arc<AtomHost>, key: String, config: Config) -> Self {
        host.pending
            .lock()
            .expect("pending threads")
            .insert(key.clone(), config);
        Self { host, key }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.host
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// The in-memory thread store of server `n`.
fn in_memory_store(n: u64) -> ThreadStoreConfig {
    ThreadStoreConfig::InMemory {
        id: format!("atomic-{}-{n}", std::process::id()),
    }
}

/// The homes whose servers a test has asked to keep their threads in Codex's
/// local store, on disk, rather than in memory.
#[cfg(test)]
static ON_DISK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Policy fixtures of one isolated residency test process.
#[cfg(all(test, unix, feature = "cold-retry-spike"))]
static RESIDENCY_FIXTURE_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[cfg(all(test, unix, feature = "cold-retry-spike"))]
fn residency_fixture_home(root: &Path, hosting: Hosting) -> PathBuf {
    root.join(match hosting {
        Hosting::Memory => "o",
        Hosting::Retained => "r",
    })
}

/// Remove the links, in `dir`, of servers that are gone: a link
/// `app-server-<pid>-<n>.sock` of another process whose socket no longer
/// answers, and that socket too. A socket that answers is a live server's,
/// whatever its pid, and stays. This is tidying, not a check: whatever it
/// cannot tell is left as it is. On Windows, where `dir` is the directory
/// of servers' sockets that only this user can open, each `<pid>-<n>.sock`
/// there is the socket itself, and is removed when it no longer answers.
async fn forget_dead_servers(dir: &Path) {
    let own = format!("{SOCKET_PREFIX}{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(SOCKET_PREFIX) || !name.ends_with(".sock") || name.starts_with(&own) {
            continue;
        }
        let link = entry.path();
        #[cfg(windows)]
        let target = link.clone();
        #[cfg(not(windows))]
        let Ok(target) = std::fs::read_link(&link) else {
            continue;
        };
        #[cfg(not(windows))]
        let target = dir.join(target);
        match codex_uds::UnixStream::connect(&target).await {
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) || names_no_socket(&e) =>
            {
                let _ = std::fs::remove_file(&link);
                // A refused connection also comes from a file that is no
                // socket: what a link names is removed only when it is a
                // socket in Codex's own socket directory.
                // `scripts/controls/stale-socket-target.row` switches this off.
                if e.kind() == std::io::ErrorKind::ConnectionRefused
                    && is_dead_codex_socket(&target).await
                {
                    let _ = std::fs::remove_file(&target);
                }
            }
            Err(_) => continue,
        }
    }
}

/// Whether connecting failed with `ENOTSOCK`, which is how macOS says the
/// path names something that is not a socket; Linux refuses the connection
/// instead. No server is there, so the link is forgotten, but what it names
/// is left, since it is not a socket.
fn names_no_socket(e: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::ENOTSOCK)
    }
    #[cfg(not(unix))]
    {
        let _ = e;
        false
    }
}

/// Whether `target` is a socket directly in Codex's socket directory, the
/// only place a server's socket is. Anything else a link names, such as a
/// file a crafted link points at, is left where it is, as is anything whose
/// kind cannot be read.
#[cfg(unix)]
async fn is_dead_codex_socket(target: &Path) -> bool {
    let Ok(sockets) = codex_uds::shared_daemon_socket_directory() else {
        return false;
    };
    // Compared as written: `..` or a link on the way is never the directory.
    // `scripts/controls/stale-socket-place.row` switches this off.
    let in_place = target.parent() == Some(sockets.as_path());
    // `scripts/controls/stale-socket-kind.row` switches this off.
    let a_socket = codex_uds::is_stale_socket_path(target).await;
    in_place && matches!(a_socket, Ok(true))
}

/// Off Unix Codex keeps no shared socket directory: a server's socket is the
/// path it advertises, removed with the entry itself, so nothing more is
/// removed here.
#[cfg(not(unix))]
async fn is_dead_codex_socket(_target: &Path) -> bool {
    false
}

/// What the server reads besides its host's configuration. It reloads its
/// configuration from its home for its own account requests, such as the
/// lookup of the workspace a ChatGPT sign-in routes to: they go to the
/// ChatGPT backend the threads use, never to Codex's default one.
///
/// Its own account status, which Codex's terminal client reads to decide
/// whether to ask a person to sign in before showing a thread, comes from the
/// model provider of that reloaded configuration: atomic's endpoint, as the
/// host's configuration names it, which needs no OpenAI sign-in, rather than
/// Codex's default provider, which does. A ChatGPT sign-in keeps Codex's
/// provider, whose account the server's authentication holds.
fn server_overrides(config: &Config) -> codex_utils_cli::CliConfigOverrides {
    let mut raw_overrides = vec![format!(
        "chatgpt_base_url={}",
        Value::String(config.chatgpt_base_url.clone())
    )];
    let provider = &config.model_provider;
    // `scripts/controls/hosted-server-provider.row` switches this off.
    if config.model_provider_id == ENDPOINT_PROVIDER_ID {
        let id = ENDPOINT_PROVIDER_ID;
        let string = |s: &str| Value::String(s.to_owned());
        raw_overrides.push(format!("model_provider={}", string(id)));
        raw_overrides.push(format!(
            "model_providers.{id}.name={}",
            string(&provider.name)
        ));
        if let Some(base_url) = &provider.base_url {
            raw_overrides.push(format!(
                "model_providers.{id}.base_url={}",
                string(base_url)
            ));
        }
        raw_overrides.push(format!(
            "model_providers.{id}.requires_openai_auth={}",
            provider.requires_openai_auth
        ));
    }
    codex_utils_cli::CliConfigOverrides { raw_overrides }
}

/// Remove the link `link` if it still names `socket`: one that names
/// another, or is no link, is another's, and stays.
fn remove_link_to(link: &Path, socket: &Path) {
    let Ok(target) = std::fs::read_link(link) else {
        return;
    };
    let target = link
        .parent()
        .map_or(target.clone(), |dir| dir.join(&target));
    if target != socket {
        return;
    }
    if let Err(e) = std::fs::remove_file(link)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        crate::log_line!(
            "atomic: warning: cannot remove the app-server's link {}: {e}",
            link.display()
        );
    }
}

/// Remove the stopped server's socket, if a socket is still there.
fn remove_socket(socket: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        match std::fs::symlink_metadata(socket) {
            Ok(meta) if meta.file_type().is_socket() => {}
            _ => return,
        }
    }
    if let Err(e) = std::fs::remove_file(socket)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        crate::log_line!(
            "atomic: warning: cannot remove the app-server's socket {}: {e}",
            socket.display()
        );
    }
}

/// A [`ServerPlan`] owned, for a server started on a runtime of its own.
struct OwnedPlan {
    paths: CodexPaths,
    codex_home: PathBuf,
    records: Option<PathBuf>,
    endpoint: ModelEndpoint,
    instructions: Arc<dyn UserInstructionsProvider>,
    socket_dir: PathBuf,
    guard: StateGuard,
    project: Option<PathBuf>,
    denied: Vec<PathBuf>,
    windows_sockets_in: PathBuf,
}

impl OwnedPlan {
    fn of(plan: &ServerPlan<'_>) -> Self {
        Self {
            paths: plan.paths.clone(),
            codex_home: plan.codex_home.to_owned(),
            records: plan.records.map(Path::to_owned),
            endpoint: plan.endpoint.clone(),
            instructions: Arc::clone(&plan.instructions),
            socket_dir: plan.socket_dir.to_owned(),
            guard: plan.guard.clone(),
            project: plan.project.map(Path::to_owned),
            denied: plan.denied.to_vec(),
            windows_sockets_in: plan.windows_sockets_in.to_owned(),
        }
    }

    fn plan(&self) -> ServerPlan<'_> {
        ServerPlan {
            paths: &self.paths,
            codex_home: &self.codex_home,
            records: self.records.as_deref(),
            endpoint: &self.endpoint,
            instructions: Arc::clone(&self.instructions),
            socket_dir: &self.socket_dir,
            guard: &self.guard,
            project: self.project.as_deref(),
            denied: &self.denied,
            windows_sockets_in: &self.windows_sockets_in,
        }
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

/// Ordinary hosts use the developer's configured authentication, kept apart
/// from every project (see `crate::signin`). Retained hosts use an anonymous
/// manager for the loopback spike.
async fn server_auth(
    endpoint: &ModelEndpoint,
    config: &Config,
    hosting: Hosting,
) -> anyhow::Result<Arc<AuthManager>> {
    match hosting {
        Hosting::Memory => {}
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        Hosting::Retained => {
            // Codex's stored-mode filter does not gate process-configured
            // workload identity, which may exchange credentials at startup.
            if codex_login::is_workload_identity_selected() {
                bail!("the retained Codex host cannot run with workload identity configured");
            }
            return Ok(AuthManager::shared_from_config_with_auth_modes(
                config,
                /*enable_codex_api_key_env*/ false,
                Vec::new(),
            )
            .await?);
        }
    }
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
/// it and the thread itself. It is shut down by [`HostedThread::stop`], or,
/// if that never runs, as the step that ran it is abandoned, when this is
/// dropped: a turn atomic stops waiting for never runs on.
pub(super) struct HostedThread {
    hosted: Arc<Hosted>,
    /// atomic's connection for this thread, made again when it closes (see
    /// [`HostedThread::request`]).
    client: tokio::sync::Mutex<Client>,
    /// Which of the server's requests that connection answers.
    answers: Answers,
    /// The turns atomic knows, in order: inherited checkpoint history,
    /// followed by the turns atomic started.
    turns: Mutex<Vec<String>>,
    /// How often its connection was made again.
    reconnects: AtomicU64,
    /// The thread's id, as the protocol spells it.
    pub(super) id: String,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
    events: mpsc::UnboundedReceiver<Event>,
    stopped: bool,
    /// Whether its approvals are left to a person (see [`Answers`]).
    attended: bool,
    /// The thread's binding to the `atomic` MCP server, forgotten after
    /// the thread is stopped (fields drop after [`Drop::drop`]).
    _tools: Option<Binding>,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    _fork: Option<HostForkedThread>,
}

impl HostedThread {
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(super) async fn flush_recorded_turn(&self) -> anyhow::Result<()> {
        self.thread
            .flush_rollout()
            .await
            .context("flush retained Codex checkpoint")
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    pub(super) async fn inherited_usage(&self) -> (i64, i64, i64) {
        if self._fork.is_some()
            && let Some(info) = self.thread.token_usage_info().await
        {
            let usage = info.total_token_usage;
            return (usage.input_tokens, usage.output_tokens, usage.total_tokens);
        }
        (0, 0, 0)
    }
    /// Whether its approvals are left to a person on a client of the server.
    pub(super) fn attended(&self) -> bool {
        self.attended
    }

    /// The thread's next event. Fails, rather than waits on, a thread that
    /// has stopped or a server that has.
    pub(super) async fn next_event(&mut self) -> anyhow::Result<Event> {
        let mut check = tokio::time::interval(Duration::from_millis(200));
        loop {
            tokio::select! {
                biased;
                event = self.events.recv() => {
                    return event.context("the app-server stopped sending the thread's events");
                }
                () = self.thread.wait_until_terminated() => bail!(THREAD_STOPPED),
                _ = check.tick() => {
                    // `scripts/controls/hosted-server-gone.row` switches this off.
                    if self.hosted.server.is_finished() {
                        bail!(SERVER_STOPPED);
                    }
                }
            }
        }
    }

    /// Shut the thread down and wait for it, a bounded time: whatever turn it
    /// runs ends, and it makes no further model call. Fails if it does not
    /// within `patience`.
    pub(super) async fn stop(&mut self, patience: Duration) -> anyhow::Result<()> {
        self.stopped = true;
        let stopped = tokio::time::timeout(patience, self.thread.shutdown_and_wait()).await;
        stopped_within(stopped, patience)
    }

    /// [`HostedThread::stop`], handing `observe` every event the thread
    /// sends until it has stopped. A turn atomic has given up on may still
    /// be running, and a model call it completes before the shutdown takes
    /// is said only in these events. They are read as the shutdown runs and,
    /// once it is done, until the server passes on the thread's last one,
    /// for at most [`STOP_EVENTS_PATIENCE`]. A thread that did not stop has
    /// only what it had sent by then read.
    pub(super) async fn stop_observing(
        &mut self,
        patience: Duration,
        mut observe: impl FnMut(&EventMsg),
    ) -> anyhow::Result<()> {
        self.stopped = true;
        let thread = Arc::clone(&self.thread);
        let shutdown = tokio::time::timeout(patience, thread.shutdown_and_wait());
        tokio::pin!(shutdown);
        let mut last = false;
        let stopped = loop {
            tokio::select! {
                biased;
                Some(event) = self.events.recv() => {
                    observe(&event.msg);
                    last |= matches!(event.msg, EventMsg::ShutdownComplete);
                }
                stopped = &mut shutdown => break stopped,
            }
        };
        let stopped = stopped_within(stopped, patience);
        if stopped.is_ok() && !last {
            let _ = tokio::time::timeout(STOP_EVENTS_PATIENCE, async {
                while let Some(event) = self.events.recv().await {
                    observe(&event.msg);
                    if matches!(event.msg, EventMsg::ShutdownComplete) {
                        break;
                    }
                }
            })
            .await;
        } else {
            while let Ok(event) = self.events.try_recv() {
                observe(&event.msg);
            }
        }
        stopped
    }

    /// Wait until the thread is idle, as `thread/read` reports it, so the
    /// next `turn/start` starts a turn rather than steering one that is
    /// still settling. Gives up after `patience`.
    pub(super) async fn await_idle(&self, patience: Duration) -> anyhow::Result<()> {
        let until = std::time::Instant::now() + patience;
        loop {
            let read = self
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
    #[cfg(test)]
    pub(super) async fn start_turn(&self, spec: &TurnSpec) -> anyhow::Result<String> {
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        return FIXTURE_TURN
            .scope((), self.start_turn_metered(spec, &Metering::none(), None))
            .await;
        #[cfg(not(all(unix, feature = "cold-retry-spike")))]
        self.start_turn_metered(spec, &Metering::none(), None).await
    }

    /// Start a turn on this thread, using its caller's admitted ticket for the send.
    pub(super) async fn start_turn_metered(
        &self,
        spec: &TurnSpec,
        meter: &Metering,
        ticket: Option<&Ticket>,
    ) -> anyhow::Result<String> {
        // An id for the turn's input that no other client can know: a turn
        // whose answer is lost is found by it (see `started_unanswered`).
        let input_id = thread_key()?;
        let mut params = json!({
            "threadId": self.id,
            "input": [{ "type": "text", "text": spec.prompt }],
            "clientUserMessageId": input_id,
        });
        if let Some(schema) = &spec.output_schema {
            params["outputSchema"] = schema.clone();
        }
        let mut client = self.client.lock().await;
        // `scripts/controls/hosted-renderer-turn-handoff.row` switches off this authorization.
        let handoff = meter.before_turn_dispatch(ticket, &self.id, &input_id, false);
        handoff.await?;
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        let grant = if client.is_managed() {
            let permit = retained_turn_permit(meter, ticket, &self.id, &input_id)?;
            Some(Arc::new(Mutex::new(Some(permit))))
        } else {
            None
        };
        let mut started = client
            .request_using(
                "turn/start",
                params.clone(),
                #[cfg(all(unix, feature = "cold-retry-spike"))]
                grant.clone(),
            )
            .await;
        // A request proven never to have enqueued can use its original grant
        // on a new connection. A request which may have enqueued is only read.
        if let Err(e) = &started
            && gone(e) == Some(false)
        {
            // `scripts/controls/hosted-turn-sent-anew.row` switches this off.
            self.reconnect(&mut client).await?;
            meter
                .before_turn_dispatch(ticket, &self.id, &input_id, true)
                .await?;
            let retry = client.request_using(
                "turn/start",
                params,
                #[cfg(all(unix, feature = "cold-retry-spike"))]
                grant,
            );
            started = retry.await;
        }
        let id = match started {
            Ok(started) => started["turn"]["id"]
                .as_str()
                .map(str::to_owned)
                .context("turn/start answered with no turn id")?,
            // It may have started: it is found, never sent again.
            // `scripts/controls/hosted-turn-resynced.row` switches this off.
            Err(e) if gone(&e) == Some(true) => {
                self.reconnect(&mut client).await?;
                self.started_unanswered(&client, &input_id)
                    .await
                    .with_context(|| format!("{e:#}"))?
            }
            Err(e) => return Err(e.context("submit user input")),
        };
        self.turns.lock().expect("thread turns").push(id.clone());
        Ok(id)
    }

    /// Send `method` on atomic's connection for this thread. When that
    /// connection has closed, as the server closes one whose queue of
    /// messages fills, or closes before the answer comes, it is made again
    /// and the request sent once more on the new one. Only a request that
    /// changes nothing when sent twice comes here: `turn/start` never does.
    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let mut client = self.client.lock().await;
        match client.request_thread_method(method, params.clone()).await {
            // `scripts/controls/hosted-request-resent.row` switches this off.
            Err(lost) if gone(&lost).is_some() => {
                self.reconnect(&mut client).await?;
                client.request_thread_method(method, params).await
            }
            answered => answered,
        }
    }

    /// Make atomic's connection for this thread again, in place of
    /// `client`, and follow the thread on it once more (`thread/resume` of
    /// a running thread), so that the server keeps it loaded and sends it
    /// what it sends the thread's clients.
    async fn reconnect(&self, client: &mut Client) -> anyhow::Result<()> {
        let fresh = self
            .hosted
            .connect(self.answers)
            .await
            .context("connect to the app-server again")?;
        if !fresh.is_managed() {
            // `scripts/controls/hosted-thread-followed-again.row` switches this off.
            fresh
                .request("thread/resume", json!({ "threadId": self.id }))
                .await
                .context("follow the Codex thread again")?;
        }
        // The private fork handle keeps its thread loaded. Its replacement
        // connection observes the existing thread without waking it.
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        if fresh.is_managed() && self._fork.is_none() {
            bail!(
                "the retained source lost its command connection before a private fork was opened"
            );
        }
        *client = fresh;
        self.reconnects.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// The turn a `turn/start` whose answer was lost started, read from the
    /// server: the one turn of the thread atomic does not know whose input
    /// carries `input_id`, the id atomic gave it. None within
    /// [`RESYNC_PATIENCE`] means it did not start, and it is not sent again;
    /// more than one new turn, or one whose input is not that one, is
    /// refused, never guessed at.
    async fn started_unanswered(&self, client: &Client, input_id: &str) -> anyhow::Result<String> {
        let known = self.turns.lock().expect("thread turns").clone();
        let until = std::time::Instant::now() + RESYNC_PATIENCE;
        loop {
            let read = client
                .request(
                    "thread/read",
                    json!({ "threadId": self.id, "includeTurns": true }),
                )
                .await
                .context("read the Codex thread again")?;
            let matching_turn = observed_turn(&read, &self.id, input_id)?.map(|turn| turn.turn_id);
            let new: Vec<&Value> = read["thread"]["turns"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|turn| {
                    turn["id"]
                        .as_str()
                        .is_some_and(|id| !known.iter().any(|k| k == id))
                })
                .collect();
            match new.as_slice() {
                [] if std::time::Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                [] => bail!(
                    "the turn was not seen to start within {RESYNC_PATIENCE:?}, and is not sent \
                     again"
                ),
                [turn] if turn["id"].as_str() == matching_turn.as_deref() => {
                    return turn["id"]
                        .as_str()
                        .map(str::to_owned)
                        .context("a turn with no id");
                }
                _ => bail!(
                    "the thread has {} turn(s) atomic did not start, and none is taken for the \
                     one it sent",
                    new.len()
                ),
            }
        }
    }

    /// The turns atomic knows, in order.
    #[cfg(test)]
    fn turns(&self) -> Vec<String> {
        self.turns.lock().expect("thread turns").clone()
    }

    /// How often atomic's connection for the thread was made again.
    #[cfg(test)]
    fn reconnects(&self) -> u64 {
        self.reconnects.load(Ordering::Relaxed)
    }

    /// Interrupt the thread's running turn, if it has one.
    pub(super) async fn interrupt(&self) -> anyhow::Result<()> {
        self.thread
            .submit(Op::Interrupt)
            .await
            .map(|_| ())
            .context("interrupt the Codex turn")
    }
}

/// How a thread's shutdown, given `patience`, ended.
fn stopped_within(
    stopped: Result<codex_core_api::CodexResult<()>, tokio::time::error::Elapsed>,
    patience: Duration,
) -> anyhow::Result<()> {
    match stopped {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(anyhow::Error::new(e).context("shut down the Codex thread")),
        Err(_) => bail!("the Codex thread did not stop within {patience:?}"),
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
        if !self.stopped {
            // `scripts/controls/hosted-thread-dropped.row` switches this off.
            stop_on_drop(Arc::clone(&self.thread));
        }
    }
}

/// Where `thread` works as it is, read from a hook that is not async
/// and runs on a worker of the runtime: on a multi-thread runtime, by
/// handing the worker's other tasks to another worker
/// (`block_in_place`) while this one waits, so that none queued behind
/// this hook, such as one holding the thread's state, waits on it; on any
/// other runtime, only if it can be read without waiting. `None` when it
/// cannot be read, which leaves the thread placed nowhere, so every move
/// of it is refused.
fn placed_now(thread: &Arc<CodexThread>) -> Option<Placed> {
    let placed = async {
        let snapshot = thread.config_snapshot().await;
        Placed {
            cwd: snapshot.cwd().clone(),
            environments: snapshot.environment_selections().to_vec(),
        }
    };
    let handle = tokio::runtime::Handle::try_current().ok()?;
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        return placed.now_or_never();
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::task::block_in_place(|| handle.block_on(placed))
    }))
    .ok()
}

/// Shut down `thread`, whose step was abandoned before it stopped it, and
/// wait for it as [`HostedThread::stop`] does, before going on: on a
/// multi-thread runtime, by blocking this worker; on any other, the
/// shutdown is started and not waited for, and that is said.
fn stop_on_drop(thread: Arc<CodexThread>) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        // No runtime: the process is ending, and the thread with it.
        return;
    };
    let stop = async move { tokio::time::timeout(STOP_PATIENCE, thread.shutdown_and_wait()).await };
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        handle.spawn(stop);
        crate::log_line!("an abandoned Codex thread is being shut down without waiting");
        return;
    }
    let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tokio::task::block_in_place(|| handle.block_on(stop))
    }));
    if !matches!(stopped, Ok(Ok(Ok(())))) {
        crate::log_line!("an abandoned Codex thread did not shut down within {STOP_PATIENCE:?}");
    }
}

type Socket = tokio_tungstenite::WebSocketStream<codex_uds::UnixStream>;

/// Which requests the server makes of atomic's connection it answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answers {
    /// Every one, with a refusal.
    Refuse,
    /// The approvals in [`LEFT_FOR_PEOPLE`] it leaves unanswered, for a
    /// person on another client; every other request it refuses.
    LeaveApprovals,
}

/// The requests an attended thread's approvals reach clients by: a
/// command's. The server sends each to every client following the thread
/// and takes the first answer, so atomic's connection, which follows its
/// threads, answering one would decide it before any person could. A file
/// change never reaches a client: atomic refuses it first (see
/// [`atom_decision`]).
const LEFT_FOR_PEOPLE: &[&str] = &[
    // `scripts/controls/attended-command-left.row` switches this off.
    "item/commandExecution/requestApproval",
];
type Replies = Arc<Mutex<Option<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>>;

enum ClientSink {
    Socket(Arc<tokio::sync::Mutex<SplitSink<Socket, Message>>>),
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    Managed(mpsc::Sender<ManagedWrite>),
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
enum ManagedWrite {
    Send(JSONRPCMessage, oneshot::Sender<std::io::Result<()>>),
    #[cfg(test)]
    Close,
}

impl ClientSink {
    async fn send(&self, message: &Value) -> Result<(), Gone> {
        match self {
            Self::Socket(sink) => sink
                .lock()
                .await
                .send(Message::Text(message.to_string().into()))
                .await
                .map_err(|error| Gone {
                    why: error.to_string(),
                    sent: true,
                }),
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            Self::Managed(writes) => {
                let message = serde_json::from_value(message.clone()).map_err(|error| Gone {
                    why: error.to_string(),
                    sent: false,
                })?;
                let (receipt, sent) = oneshot::channel();
                writes
                    .send(ManagedWrite::Send(message, receipt))
                    .await
                    .map_err(|_| Gone {
                        why: "the retained Codex connection closed before enqueue".into(),
                        sent: false,
                    })?;
                // Only a returned transport rejection proves that the
                // server did not receive the request. An ack lost after the
                // handoff to the pump must still be reconciled as possibly sent.
                sent.await
                    .map_err(|error| Gone {
                        why: error.to_string(),
                        sent: true,
                    })?
                    .map_err(|error| Gone {
                        why: error.to_string(),
                        sent: false,
                    })
            }
        }
    }
}

/// Route a received JSON-RPC message to its pending request, or return an
/// approval refusal to send back. Notifications never own Atomic's state.
fn client_reply(message: Value, replies: &Replies, answers: Answers) -> Option<Value> {
    match (message.get("id"), message.get("method")) {
        (Some(id), None) => {
            let id = id.as_i64()?;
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
            None
        }
        (Some(id), Some(method)) => {
            if answers == Answers::LeaveApprovals
                && method
                    .as_str()
                    .is_some_and(|m| LEFT_FOR_PEOPLE.contains(&m))
            {
                return None;
            }
            Some(json!({
                "id": id,
                "error": {
                    "code": -32000,
                    "message": "atomic answers no request from the app-server"
                }
            }))
        }
        _ => None,
    }
}

#[cfg(all(unix, feature = "cold-retry-spike"))]
fn retained_turn_permit(
    meter: &Metering,
    ticket: Option<&Ticket>,
    thread_id: &str,
    input_id: &str,
) -> anyhow::Result<ManagedPermit> {
    #[cfg(test)]
    if FIXTURE_TURN.try_with(|_| ()).is_ok() {
        return Ok(ManagedPermit::FixtureInput);
    }
    let grant = meter
        .turn_dispatch_grant(ticket, thread_id, input_id)?
        .context("the retained Codex turn has no admitted graph grant")?;
    Ok(ManagedPermit::Turn(grant))
}

/// Atomic's JSON-RPC connection to Codex. Ordinary servers use the same
/// WebSocket transport as `codex --remote unix://…`. Retained servers use
/// the process-local embedding connector. A task reads every
/// frame, so the server never waits on atomic to take its notifications;
/// it passes each reply to its request and drops the notifications, and
/// answers every request the server makes of atomic with a refusal, but for
/// an attended thread's approvals (see [`Answers`]).
struct Client {
    sink: ClientSink,
    replies: Replies,
    next: AtomicI64,
    reader: tokio::task::JoinHandle<()>,
    #[cfg(all(unix, feature = "cold-retry-spike"))]
    managed: Option<(u64, ManagedRequests)>,
    /// Close the connection once the next request's answer has come,
    /// before it is read, as a connection the server drops loses it.
    #[cfg(test)]
    cut_after_send: std::sync::atomic::AtomicBool,
}

/// Why a request got no answer: atomic's connection to the server had
/// closed, so it was never sent, or it closed once the request may have
/// gone out, before the answer came.
#[derive(Debug)]
struct Gone {
    why: String,
    /// Whether the server may have had the request.
    sent: bool,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Gone {}

/// Whether `e` says atomic's connection closed (see [`Gone`]): `Some`,
/// with whether the request may have reached the server, if it did.
fn gone(e: &anyhow::Error) -> Option<bool> {
    e.downcast_ref::<Gone>().map(|gone| gone.sent)
}

impl Client {
    async fn connect(socket: &Path, answers: Answers) -> anyhow::Result<Self> {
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
                    if let Some(refusal) = client_reply(message, &replies, answers) {
                        let _ = sink
                            .lock()
                            .await
                            .send(Message::Text(refusal.to_string().into()))
                            .await;
                    }
                }
                // Closed: every request still waiting fails.
                replies.lock().expect("app-server replies").take();
            }
        });
        Self::new(ClientSink::Socket(sink), replies, reader)
            .initialize(&socket.display().to_string())
            .await
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn connect_managed(
        connector: &ManagedLocalConnector,
        requests: ManagedRequests,
        answers: Answers,
    ) -> anyhow::Result<Self> {
        let mut connection = connector
            .connect()
            .await
            .context("register retained Codex client")?;
        let connection_id = connection.connection_id().0;
        let (sink, mut writes) = mpsc::channel(8);
        let replies: Replies = Arc::new(Mutex::new(Some(HashMap::new())));
        let reader = tokio::spawn({
            let replies = Arc::clone(&replies);
            async move {
                loop {
                    tokio::select! {
                        outgoing = connection.receive() => {
                            let Some(outgoing) = outgoing else { break };
                            let Ok(message) = serde_json::to_value(outgoing) else { continue };
                            if let Some(refusal) = client_reply(message, &replies, answers)
                                && let Ok(refusal) = serde_json::from_value(refusal)
                            {
                                let _ = connection.send(refusal);
                            }
                        }
                        write = writes.recv() => match write {
                            Some(ManagedWrite::Send(message, sent)) => {
                                let _ = sent.send(connection.send(message));
                            }
                            #[cfg(test)]
                            Some(ManagedWrite::Close) => break,
                            None => break,
                        }
                    }
                }
                replies.lock().expect("app-server replies").take();
            }
        });
        let mut client = Self::new(ClientSink::Managed(sink), replies, reader);
        client.managed = Some((connection_id, requests));
        client.initialize("the managed local transport").await
    }

    fn new(sink: ClientSink, replies: Replies, reader: tokio::task::JoinHandle<()>) -> Self {
        Self {
            sink,
            replies,
            next: AtomicI64::new(1),
            reader,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            managed: None,
            #[cfg(test)]
            cut_after_send: std::sync::atomic::AtomicBool::new(false),
        }
    }

    async fn initialize(self, target: &str) -> anyhow::Result<Self> {
        let initialized = self
            .request(
                "initialize",
                json!({
                    "clientInfo": { "name": "atomic", "version": env!("CARGO_PKG_VERSION") },
                    "capabilities": { "experimentalApi": true }
                }),
            )
            .await
            .context("initialize atomic's app-server connection")?;
        // What Codex's app-server answers: its user agent and home. Anything
        // else that answers there is no app-server.
        if !is_app_server_greeting(&initialized) {
            bail!("what answers at {target} is not Codex's app-server");
        }
        self.notify("initialized").await?;
        Ok(self)
    }

    /// Whether the connection has closed: its reader has seen it end.
    #[cfg(test)]
    fn closed(&self) -> bool {
        self.reader.is_finished() || self.replies.lock().expect("app-server replies").is_none()
    }

    /// Close the connection, as a server that drops a client does, and wait
    /// until its reader has seen it close.
    #[cfg(test)]
    async fn cut(&self) {
        match &self.sink {
            ClientSink::Socket(sink) => {
                let _ = sink.lock().await.close().await;
            }
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            ClientSink::Managed(sink) => {
                let _ = sink.send(ManagedWrite::Close).await;
            }
        }
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !self.closed() && std::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn notify(&self, method: &str) -> anyhow::Result<()> {
        let message = json!({ "method": method });
        self.sink
            .send(&message)
            .await
            .with_context(|| format!("send {method} to the app-server"))
    }

    fn is_managed(&self) -> bool {
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        return self.managed.is_some();
        #[cfg(not(all(unix, feature = "cold-retry-spike")))]
        false
    }

    async fn request_thread_method(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        if method == "thread/name/set" && self.is_managed() {
            return self.request_thread_lifecycle(method, params).await;
        }
        self.request(method, params).await
    }

    async fn request_thread_lifecycle(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        if self.is_managed() {
            return self
                .request_managed(method, params, ManagedPermit::ThreadLifecycle)
                .await;
        }
        self.request(method, params).await
    }

    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.request_using(
            method,
            params,
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            None,
        )
        .await
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn request_managed(
        &self,
        method: &str,
        params: Value,
        permit: ManagedPermit,
    ) -> anyhow::Result<Value> {
        self.request_using(method, params, Some(Arc::new(Mutex::new(Some(permit)))))
            .await
    }

    #[cfg(all(test, unix, feature = "cold-retry-spike"))]
    async fn request_fixture_input(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.request_managed(method, params, ManagedPermit::FixtureInput)
            .await
    }

    /// Send one request and wait for its reply.
    async fn request_using(
        &self,
        method: &str,
        params: Value,
        #[cfg(all(unix, feature = "cold-retry-spike"))] grant: Option<ManagedGrant>,
    ) -> anyhow::Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let message = json!({ "id": id, "method": method, "params": params });
        #[cfg(all(unix, feature = "cold-retry-spike"))]
        let _pending = if let Some(grant) = grant {
            let (connection, requests) = self
                .managed
                .as_ref()
                .context("no managed Codex connection")?;
            let expected = serde_json::from_value::<ClientRequest>(message.clone())?;
            let key = (*connection, id);
            requests
                .lock()
                .expect("managed Codex requests")
                .insert(key, (expected, grant));
            Some(PendingManagedRequest {
                request: key,
                requests: Arc::clone(requests),
            })
        } else {
            None
        };
        let (tx, rx) = oneshot::channel();
        match self.replies.lock().expect("app-server replies").as_mut() {
            Some(replies) => replies.insert(id, tx),
            None => {
                return Err(anyhow::Error::new(Gone {
                    why: format!("the app-server closed atomic's connection before {method}"),
                    sent: false,
                }));
            }
        };
        let sent = self.sink.send(&message).await;
        if let Err(e) = sent {
            if let Some(replies) = self.replies.lock().expect("app-server replies").as_mut() {
                replies.remove(&id);
            }
            return Err(anyhow::Error::new(Gone {
                why: format!("send {method} to the app-server: {e}"),
                sent: e.sent,
            }));
        }
        #[cfg(all(test, unix, feature = "cold-retry-spike"))]
        if method == "turn/start" {
            let _ = TURN_START_TRAFFIC.try_with(|traffic| {
                traffic.lock().expect("turn/start traffic").sent += 1;
            });
        }
        // Its answer is lost: it comes, and the connection closes before it
        // is read.
        #[cfg(test)]
        if self.cut_after_send.swap(false, Ordering::SeqCst) {
            let _reply = tokio::time::timeout(REQUEST_PATIENCE, rx).await;
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            if method == "turn/start"
                && let Ok(Ok(Ok(accepted))) = _reply
            {
                let _ = TURN_START_TRAFFIC.try_with(|traffic| {
                    traffic.lock().expect("turn/start traffic").discarded =
                        Some((message["params"]["clientUserMessageId"].clone(), accepted));
                });
            }
            self.cut().await;
            return Err(anyhow::Error::new(Gone {
                why: format!("the app-server closed atomic's connection during {method}"),
                sent: true,
            }));
        }
        match tokio::time::timeout(REQUEST_PATIENCE, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            // A server's error can echo what it was sent.
            Ok(Ok(Err(error))) => {
                bail!("{method} failed: {}", crate::redact::excerpt(&error, 4096))
            }
            Ok(Err(_)) => Err(anyhow::Error::new(Gone {
                why: format!("the app-server closed atomic's connection during {method}"),
                sent: true,
            })),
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
        match &self.sink {
            ClientSink::Socket(sink) => {
                if let Ok(mut sink) = sink.try_lock() {
                    let _ = sink.close().now_or_never();
                }
            }
            #[cfg(all(unix, feature = "cold-retry-spike"))]
            ClientSink::Managed(_) => {}
        }
    }
}

/// Run `command` as Codex's terminal client runs a person's `!` command,
/// with `thread/shellCommand`: outside every sandbox, on a thread of a
/// hosted server for the Codex home `home`, whose working directory is
/// `cwd` and whose commands get this process's environment with `env` set,
/// as the session a person opens in a project gives them. Returns once
/// `done` exists, or fails after `patience`.
#[cfg(any(test, feature = "fake-model"))]
pub async fn person_shell_command(
    home: &Path,
    cwd: &Path,
    env: &[(&str, &str)],
    command: &str,
    done: &Path,
    patience: Duration,
) -> anyhow::Result<()> {
    use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
    let model = crate::testing::FakeModel::start(Vec::new()).await?;
    let endpoint = ModelEndpoint {
        base_url: model.base_url(),
        model: "synthetic".into(),
        api_key_env: None,
        sign_in: None,
    };
    let paths = CodexPaths::without_helpers();
    let hosted = Hosted::for_plan(ServerPlan {
        paths: &paths,
        codex_home: home,
        records: None,
        endpoint: &endpoint,
        instructions: Arc::new(NoHostInstructions),
        socket_dir: home,
        guard: &StateGuard::NoProjectState,
        project: None,
        denied: &[],
        windows_sockets_in: home,
    })
    .await?;
    let mut config = new_config(&endpoint, home, cwd, CodexPaths::without_helpers().0).await?;
    config.permissions.shell_environment_policy = ShellEnvironmentPolicy {
        inherit: ShellEnvironmentPolicyInherit::All,
        ignore_default_excludes: true,
        exclude: Vec::new(),
        r#set: env
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        include_only: Vec::new(),
        use_profile: false,
    };
    let mut thread = hosted.start_thread(config, None, None, false, &[]).await?;
    let client = Client::connect(hosted.socket(), Answers::Refuse).await?;
    client
        .request(
            "thread/shellCommand",
            json!({ "threadId": thread.id, "command": command }),
        )
        .await
        .context("thread/shellCommand")?;
    let until = std::time::Instant::now() + patience;
    while !done.exists() {
        if std::time::Instant::now() > until {
            bail!("the shell command did not finish in {patience:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    thread.stop(Duration::from_secs(10)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    use crate::testing::stock::ApprovalKind;
    #[cfg(unix)]
    use crate::testing::stock::StockClient;
    use crate::testing::{FakeModel, Reply};

    #[derive(Debug)]
    struct OneTool;

    impl NativeToolHost for OneTool {
        fn specs(&self) -> Vec<NativeToolSpec> {
            vec![NativeToolSpec {
                name: "graph_ready",
                description: "Answer pong.",
                parameters: json!({"type": "object", "properties": {}}),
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

    /// Another process's links are forgotten when what they name is gone
    /// or refuses connections, but only a dead socket in Codex's socket
    /// directory is removed with its link: a file, a socket elsewhere and
    /// a file in that directory survive a crafted link, and a link whose
    /// target cannot be reached for another reason is kept.
    #[cfg(unix)]
    #[test]
    fn only_a_dead_codex_socket_is_removed_with_its_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::os::unix::net::UnixListener;
        crate::testing::on_codex_runtime(async {
            let dir = scratch("forget");
            let sockets =
                codex_uds::prepare_shared_daemon_socket_directory().expect("Codex's socket dir");
            let pid = std::process::id();
            let link = |n: u32, target: &Path| {
                let link = dir.join(format!("app-server-0-{n}.sock"));
                symlink(target, &link).expect("link");
                link
            };
            // A dead socket: bound, then its listener dropped.
            let dead_socket = |path: &Path| {
                drop(UnixListener::bind(path).expect("bind"));
                assert!(path.exists(), "{} stays behind", path.display());
            };
            let file = dir.join("precious.txt");
            std::fs::write(&file, "keep me").expect("file");
            let to_file = link(1, &file);
            let elsewhere = dir.join("elsewhere.sock");
            dead_socket(&elsewhere);
            let to_elsewhere = link(2, &elsewhere);
            let codex_file = sockets.join(format!("atomic-test-file-{pid}"));
            std::fs::write(&codex_file, "keep me too").expect("file in Codex's dir");
            let to_codex_file = link(3, &codex_file);
            let codex_dead = sockets.join(format!("atomic-test-dead-{pid}.sock"));
            dead_socket(&codex_dead);
            let to_codex_dead = link(4, &codex_dead);
            // Behind a directory atomic may not search: permission denied.
            let locked = dir.join("locked");
            std::fs::create_dir(&locked).expect("locked dir");
            let to_locked = link(5, &locked.join("s.sock"));
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
                .expect("lock");
            // A link to itself: a loop.
            let looped = dir.join("app-server-0-6.sock");
            symlink(&looped, &looped).expect("loop");

            forget_dead_servers(&dir).await;
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
                .expect("unlock");

            assert_eq!(std::fs::read_to_string(&file).expect("the file"), "keep me");
            assert!(
                elsewhere.exists(),
                "a socket outside Codex's directory was removed"
            );
            assert_eq!(
                std::fs::read_to_string(&codex_file).expect("the file in Codex's dir"),
                "keep me too"
            );
            assert!(
                !codex_dead.exists(),
                "the dead socket in Codex's directory stays"
            );
            for gone in [&to_file, &to_elsewhere, &to_codex_file, &to_codex_dead] {
                assert!(gone.symlink_metadata().is_err(), "{} stays", gone.display());
            }
            for kept in [&to_locked, &looped] {
                assert!(
                    kept.symlink_metadata().is_ok(),
                    "{} was removed",
                    kept.display()
                );
            }
            let _ = std::fs::remove_file(&codex_file);
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    /// A hosted server for a fresh Codex home, on `model`.
    async fn hosted(home: &Path, model: &FakeModel) -> Arc<Hosted> {
        hosted_at(home, &endpoint_of(model)).await
    }

    async fn hosted_at(home: &Path, endpoint: &ModelEndpoint) -> Arc<Hosted> {
        let paths = CodexPaths::without_helpers();
        Hosted::for_plan(ServerPlan {
            paths: &paths,
            codex_home: home,
            records: None,
            endpoint,
            instructions: Arc::new(NoHostInstructions),
            socket_dir: home,
            guard: &StateGuard::NoProjectState,
            project: None,
            denied: &[],
            windows_sockets_in: home,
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
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o000))
                .expect("make the home unsearchable");
            let started = Hosted::for_plan(ServerPlan {
                paths: &paths,
                codex_home: &home,
                records: None,
                endpoint: &endpoint,
                instructions: Arc::new(NoHostInstructions),
                socket_dir: &home,
                guard: &StateGuard::NoProjectState,
                project: None,
                denied: &[],
                windows_sockets_in: &home,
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
                .start_thread(config, None, None, false, &[])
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
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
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
                None,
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
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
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

    fn endpoint_of(model: &FakeModel) -> ModelEndpoint {
        ModelEndpoint {
            base_url: model.base_url(),
            model: "synthetic".into(),
            api_key_env: None,
            sign_in: None,
        }
    }

    /// One turn of `prompt` on a hosted thread of `home`, with `meter`.
    async fn one_hosted_turn(
        home: &Path,
        model: &FakeModel,
        meter: &Metering,
        prompt: &str,
        tools: Option<Arc<dyn NativeToolHost>>,
    ) -> anyhow::Result<(String, ThreadReport)> {
        converse_async(
            &CodexPaths::without_helpers(),
            home,
            home,
            &endpoint_of(model),
            meter,
            &StateGuard::NoProjectState,
            None,
            &TurnSpec {
                prompt: prompt.into(),
                native_tools: tools,
                ..TurnSpec::default()
            },
            |_| std::future::ready(None),
        )
        .await
    }

    /// A model that answers its first call three seconds late with a call
    /// of a tool no thread has, which, were the turn still running, Codex
    /// would answer and call the model again.
    async fn slow_tool_caller() -> FakeModel {
        FakeModel::start(vec![
            Reply::Delayed {
                after: Duration::from_secs(3),
                reply: Box::new(Reply::Tool {
                    name: "graph_absent".into(),
                    arguments: json!({}),
                }),
            },
            Reply::Text("pong".into()),
        ])
        .await
        .expect("fake model")
    }

    /// A meter that gives every turn one second.
    struct OneSecond;

    impl crate::usage::Meter for OneSecond {
        fn admit(&self, call: crate::usage::Call) -> crate::usage::MeterFuture<'_, Ticket> {
            Box::pin(async move {
                Ok(Ticket {
                    request: "run-1:step:0".into(),
                    attempt: 1,
                    model: call.model,
                    admitted: std::time::Instant::now(),
                    limit: crate::usage::Limit {
                        output_tokens: None,
                        time: Some(Duration::from_secs(1)),
                    },
                    bounded_by: None,
                    release: crate::usage::Release::default(),
                })
            })
        }

        fn settle(&self, _: Ticket, _: Outcome) -> crate::usage::MeterFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    /// A turn cut off at its reserved time makes no model call after atomic
    /// has returned from it: its thread is shut down, not left running on
    /// the server.
    #[test]
    fn a_cut_off_turn_makes_no_model_call_after_atomic_returns() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("cut-off");
            let model = slow_tool_caller().await;
            let ended = one_hosted_turn(
                &home,
                &model,
                &Metering::new(Arc::new(OneSecond)),
                "ping",
                None,
            )
            .await;
            let error = ended.expect_err("cut off");
            assert!(format!("{error:#}").contains("cut off"), "{error:#}");
            assert_eq!(model.calls(), 1, "calls when atomic returned");
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(model.calls(), 1, "a call made after atomic returned");
        });
    }

    /// A turn whose interrupt landed before its input did runs on after
    /// atomic gives up on it. Each model call it completes before its
    /// thread has stopped is charged: here both of its calls complete while
    /// nothing reads the thread's events, and the turn is settled with both.
    #[test]
    fn a_turn_running_on_after_its_cut_off_is_charged_each_call_it_completed() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("charged-until-stopped");
            let model = FakeModel::start(vec![
                Reply::Tool {
                    name: "graph_absent".into(),
                    arguments: json!({}),
                },
                Reply::Text("pong".into()),
            ])
            .await
            .expect("fake model");
            let hosted = hosted(&home, &model).await;
            let config = new_config(
                &endpoint_of(&model),
                &home,
                &home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("a thread's configuration");
            let mut thread = hosted
                .start_thread(config, None, None, false, &[])
                .await
                .expect("a thread");
            // The cut-off's interrupt, with no turn yet to take, then the
            // turn's input.
            thread.interrupt().await.expect("interrupt");
            thread
                .start_turn(&TurnSpec {
                    prompt: "ping".into(),
                    ..TurnSpec::default()
                })
                .await
                .expect("start the turn");
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while model.calls() < 2 {
                assert!(
                    std::time::Instant::now() < until,
                    "the turn made {} calls",
                    model.calls()
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            thread
                .await_idle(Duration::from_secs(30))
                .await
                .expect("the turn completes");
            // What atomic saw of the turn before it gave up: nothing.
            let mut progress = Progress::default();
            stop_observing(&mut thread, &mut progress)
                .await
                .expect("the thread stops");
            let both = Usage {
                input_tokens: 2,
                output_tokens: 2,
            };
            assert_eq!(
                settled_as(&progress, (0, 0), true, true),
                Some(Settled {
                    outcome: Outcome::Reported(both),
                    grown: both,
                    totals: (2, 2, 4),
                }),
                "{progress:?}"
            );
            assert_eq!(model.calls(), 2);
        });
    }

    /// Nor does a turn whose step is abandoned, its future dropped, as a
    /// caller's timeout drops it: the thread is shut down as it is dropped.
    #[test]
    fn an_abandoned_turn_makes_no_model_call_after_its_step_is_dropped() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("abandoned");
            let model = slow_tool_caller().await;
            {
                let meter = Metering::none();
                let turn = one_hosted_turn(&home, &model, &meter, "ping", None);
                tokio::pin!(turn);
                // Driven until its model call is in flight, then dropped, as
                // a caller's timeout would drop it.
                let until = std::time::Instant::now() + Duration::from_secs(30);
                while model.calls() < 1 {
                    assert!(std::time::Instant::now() < until, "the turn never called");
                    tokio::select! {
                        ended = &mut turn => panic!("the turn ended: {ended:?}"),
                        () = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                }
            }
            assert_eq!(model.calls(), 1, "calls when the step was dropped");
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(model.calls(), 1, "a call made after the step was dropped");
        });
    }

    /// A turn whose server stops under it fails, and says so, instead of
    /// waiting forever for events that will not come.
    #[test]
    fn a_turn_whose_server_stops_fails_and_says_so() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("server-stops");
            let gate = home.join("never");
            let model = FakeModel::start(vec![Reply::Gated {
                file: gate,
                reply: Box::new(Reply::Text("pong".into())),
            }])
            .await
            .expect("fake model");
            let hosted = hosted(&home, &model).await;
            let turn = tokio::spawn({
                let home = home.clone();
                async move {
                    let model = model;
                    let ended =
                        one_hosted_turn(&home, &model, &Metering::none(), "ping", None).await;
                    (ended, model)
                }
            });
            // Once the turn waits on the model, the server goes.
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while hosted.host.threads.lock().expect("threads").is_empty() {
                assert!(std::time::Instant::now() < until, "the turn never started");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            hosted.server.abort();
            let (ended, _model) = tokio::time::timeout(Duration::from_secs(30), turn)
                .await
                .expect("the turn ended")
                .expect("the turn's task");
            let error = ended.expect_err("the server stopped");
            assert!(format!("{error:#}").contains(SERVER_STOPPED), "{error:#}");
        });
    }

    /// Every file under `dir`, at any depth.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut queue = vec![dir.to_owned()];
        while let Some(dir) = queue.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => queue.push(entry.path()),
                    Ok(kind) if kind.is_file() => found.push(entry.path()),
                    _ => {}
                }
            }
        }
        found
    }

    /// A hosted turn leaves nothing of itself on disk: no skill bundled
    /// with Codex installed in the home, no rollout or thread record (the
    /// server keeps its threads in memory), and no log of the server's own
    /// holding what the turn sent; the server writes no log at all.
    #[test]
    fn a_hosted_turn_leaves_no_skill_log_or_record_on_disk() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("nothing-on-disk");
            let model = FakeModel::start(vec![Reply::Text("pong".into())])
                .await
                .expect("fake model");
            let canary = "HOSTED-TURN-CANARY-a8f3";
            let (answer, _) = one_hosted_turn(&home, &model, &Metering::none(), canary, None)
                .await
                .expect("one turn");
            assert_eq!(answer, "pong");
            assert!(
                model.requests()[0].to_string().contains(canary),
                "the turn sent it"
            );
            assert!(
                !home.join("skills").exists(),
                "bundled skills were installed"
            );
            assert!(!home.join("sessions").exists(), "a rollout was written");
            // The state databases the server creates, as the availability
            // notes list them: change both together.
            let mut databases: Vec<String> = files_under(&home)
                .iter()
                .filter_map(|f| {
                    f.file_name()?
                        .to_str()?
                        .strip_suffix(".sqlite")
                        .map(str::to_owned)
                })
                .collect();
            databases.sort();
            assert_eq!(
                databases,
                ["goals_1", "logs_2", "memories_1", "queue_1", "state_5"]
            );
            for file in files_under(&home) {
                let bytes = std::fs::read(&file).unwrap_or_default();
                assert!(
                    !bytes.windows(canary.len()).any(|w| w == canary.as_bytes()),
                    "{} holds what the turn sent",
                    file.display()
                );
            }
            let hosted = hosted(&home, &model).await;
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let upload = client
                .request("feedback/upload", json!({ "classification": "bug" }))
                .await
                .expect_err("feedback upload");
            assert!(format!("{upload:#}").contains("disabled"), "{upload:#}");
        });
    }

    /// A thread start abandoned before it was answered, or refused, leaves
    /// no configuration waiting under its key, and no hooks.
    #[test]
    fn a_thread_start_abandoned_or_refused_leaves_nothing_waiting() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("abandoned-start");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let endpoint = endpoint_of(&model);
            let config = || new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0);
            // Abandon a start that has registered its config but has not sent
            // the key to the server, regardless of how fast the server runs.
            {
                let inserted = Arc::new(tokio::sync::Notify::new());
                let start =
                    hosted.start_thread(config().await.expect("config"), None, None, false, &[]);
                let start = PENDING_START_INSERTED.scope(Arc::clone(&inserted), start);
                tokio::pin!(start);
                tokio::select! {
                    registered = tokio::time::timeout(START_PATIENCE, inserted.notified()) => {
                        registered.expect("thread start did not register its configuration");
                    }
                    _ = &mut start => panic!("the start finished before abandonment"),
                }
                let waiting = hosted.host.pending.lock().expect("pending").len();
                assert_eq!(waiting, 1, "the configuration waits while the start does");
            }
            assert!(hosted.host.pending.lock().expect("pending").is_empty());
            assert!(hosted.host.threads.lock().expect("threads").is_empty());
            // Refused after it started: a name the server will not set.
            let refused = hosted
                .start_thread(
                    config().await.expect("config"),
                    None,
                    Some("   "),
                    false,
                    &[],
                )
                .await;
            let error = refused.err().expect("a thread named with nothing");
            assert!(
                format!("{error:#}").contains("name the Codex thread"),
                "{error:#}"
            );
            assert!(hosted.host.pending.lock().expect("pending").is_empty());
            assert!(hosted.host.threads.lock().expect("threads").is_empty());
        });
    }

    /// Dropping a waiting start after another thread panicked still releases
    /// its key. A clean-up panic here could abort an already unwinding test.
    #[test]
    fn abandoning_a_thread_start_removes_its_key_from_a_poisoned_map() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("poisoned-pending");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let config = new_config(
                &endpoint_of(&model),
                &home,
                &home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("config");
            let pending = Pending::insert(Arc::clone(&hosted.host), "waiting".into(), config);
            let map = &hosted.host.pending;
            let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _held = map.lock().expect("pending");
                panic!("failed while inspecting a pending start");
            }));
            assert!(failure.is_err() && map.is_poisoned());
            drop(pending);
            assert!(
                map.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_empty()
            );
        });
    }

    /// Two atoms' threads on one server, at once: the one given atomic tools
    /// is offered them, through the `atomic` MCP server, and the other is
    /// not.
    #[test]
    fn only_the_thread_given_atomic_tools_is_offered_them() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("tools-per-thread");
            let gate = home.join("release");
            let model = FakeModel::respond({
                let gate = gate.clone();
                move |request| {
                    if request.to_string().contains("WITH-TOOLS") {
                        Reply::Gated {
                            file: gate.clone(),
                            reply: Box::new(Reply::Text("with".into())),
                        }
                    } else {
                        Reply::Text("without".into())
                    }
                }
            })
            .await
            .expect("fake model");
            let model = Arc::new(model);
            let with = tokio::spawn({
                let (home, model) = (home.clone(), Arc::clone(&model));
                async move {
                    one_hosted_turn(
                        &home,
                        &model,
                        &Metering::none(),
                        "WITH-TOOLS",
                        Some(Arc::new(OneTool)),
                    )
                    .await
                }
            });
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while model.calls() < 1 {
                assert!(
                    std::time::Instant::now() < until,
                    "the first turn never called"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let (answer, _) = one_hosted_turn(&home, &model, &Metering::none(), "PLAIN", None)
                .await
                .expect("the plain turn");
            assert_eq!(answer, "without");
            std::fs::write(&gate, "").expect("release the first turn");
            let (answer, _) = with
                .await
                .expect("the first turn's task")
                .expect("the first turn");
            assert_eq!(answer, "with");
            let offered = |marker: &str| {
                model
                    .requests()
                    .iter()
                    .find(|r| r.to_string().contains(marker))
                    .map(|r| r["tools"].to_string().contains("graph_ready"))
                    .expect("a request")
            };
            assert!(
                offered("WITH-TOOLS"),
                "the thread with tools was not offered them"
            );
            assert!(!offered("PLAIN"), "the other thread was offered them");
        });
    }

    /// A thread whose `atomic` MCP server will not serve it, here because
    /// its token was forgotten, does not start: it never runs without the
    /// tools its atom was given, and no model is called.
    #[test]
    fn a_thread_its_atomic_server_refuses_does_not_start() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-refused");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let mut config = new_config(
                &endpoint_of(&model),
                &home,
                &home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("config");
            let forgotten = hosted.atomic_tools(Arc::new(OneTool)).expect("a binding");
            config.mcp_servers = Constrained::allow_any(HashMap::from([(
                crate::codex::atomic_mcp::SERVER_NAME.to_owned(),
                forgotten.server_config(),
            )]));
            drop(forgotten);
            let refused = hosted.start_thread(config, None, None, false, &[]).await;
            let error = refused.err().expect("a thread its atomic server refuses");
            let error = format!("{error:#}");
            assert!(
                error.contains("required MCP servers failed to initialize: atomic:")
                    && error.contains("HTTP 401"),
                "{error}"
            );
            assert_eq!(model.calls(), 0);
            assert!(hosted.host.threads.lock().expect("threads").is_empty());
        });
    }

    /// A client of the socket calls an atom thread's atomic tools directly,
    /// with `mcpServer/tool/call` and no model, and is served as that
    /// thread; the thread has no other server of atomic's to call.
    #[test]
    fn a_client_calls_an_atom_threads_atomic_tools_directly() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-direct");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let mut config = new_config(
                &endpoint_of(&model),
                &home,
                &home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("config");
            let binding = hosted.atomic_tools(Arc::new(OneTool)).expect("a binding");
            config.mcp_servers = Constrained::allow_any(HashMap::from([(
                crate::codex::atomic_mcp::SERVER_NAME.to_owned(),
                binding.server_config(),
            )]));
            let mut thread = hosted
                .start_thread(config, Some(binding), None, false, &[])
                .await
                .expect("a thread");
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let call = |server: &'static str| {
                client.request(
                    "mcpServer/tool/call",
                    json!({ "threadId": thread.id, "server": server,
                            "tool": "graph_ready", "arguments": {} }),
                )
            };
            let served = call("atomic").await.expect("a direct call");
            assert_eq!(served["content"][0]["text"], json!("\"pong\""), "{served}");
            let admin = call("atomic-admin").await.expect_err("no admin server");
            let admin = format!("{admin:#}");
            assert!(admin.contains("atomic-admin"), "{admin}");
            assert_eq!(model.calls(), 0);
            thread.stop(STOP_PATIENCE).await.expect("stop the thread");
        });
    }

    /// A server whose `atomic` MCP server has stopped is not used again:
    /// the next turn for its home starts a new one.
    #[test]
    fn a_server_whose_atomic_server_stopped_is_replaced() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-mcp-gone");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let first = hosted(&home, &model).await;
            assert!(Arc::ptr_eq(&first, &hosted(&home, &model).await));
            let mcp = first.atomic_mcp.as_ref().expect("an MCP server");
            mcp.stop();
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while !mcp.is_finished() {
                assert!(std::time::Instant::now() < until, "the MCP server ran on");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let second = hosted(&home, &model).await;
            assert!(
                !Arc::ptr_eq(&first, &second),
                "a server with no MCP server was used again"
            );
            first.server.abort();
        });
    }

    /// Stopping a server ends every task it spawned: a client's connection
    /// to it closes, nothing answers at its socket any more, and its socket,
    /// its own link and the project's link that names it are gone, while a
    /// link that names another server stays.
    #[cfg(unix)]
    #[test]
    fn a_stopped_server_leaves_no_task_or_socket_behind() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("stopped");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            advertise_app_server(&home);
            let server = hosted(&home, &model).await;
            let project_link = home.join(APP_SERVER_LINK);
            assert_eq!(
                std::fs::read_link(&project_link).expect("the project's link"),
                server.socket()
            );
            assert!(std::fs::symlink_metadata(server.advertised_socket()).is_ok());
            let client = Client::connect(server.socket(), Answers::Refuse)
                .await
                .expect("a client");
            client
                .request("thread/loaded/list", json!({}))
                .await
                .expect("an answer while it runs");
            let other = home.join("another-link.sock");
            std::os::unix::fs::symlink(home.join("elsewhere.sock"), &other).expect("a link");

            assert!(
                server.stop(STOP_PATIENCE).await,
                "the server stopped in time"
            );
            assert!(server.server.is_finished(), "the server's task ended");
            assert!(!server.running());
            let asked = client.request("thread/loaded/list", json!({})).await;
            assert!(
                asked.is_err(),
                "the connection outlived the server: {asked:?}"
            );
            let connected = codex_uds::UnixStream::connect(server.socket()).await;
            assert!(connected.is_err(), "something answers at the socket");
            for gone in [
                server.socket(),
                server.advertised_socket(),
                project_link.as_path(),
            ] {
                assert!(
                    matches!(
                        std::fs::symlink_metadata(gone),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound
                    ),
                    "{} is still there",
                    gone.display()
                );
            }
            assert!(
                std::fs::symlink_metadata(&other).is_ok(),
                "another's link was removed"
            );
            let again = hosted(&home, &model).await;
            assert!(
                !Arc::ptr_eq(&again, &server),
                "a stopped server was used again"
            );
            assert!(again.stop(STOP_PATIENCE).await);
        });
    }

    /// Stopping removes a link only while it names the stopped server's
    /// socket, and the socket only while it is one: a directory where a link
    /// was, a link to another socket, a link in a directory atomic may not
    /// change, and a file that is no socket all stay.
    #[cfg(unix)]
    #[test]
    fn stopping_removes_only_what_names_its_server() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("forget");
        std::fs::create_dir_all(&dir).expect("a directory");
        let socket = dir.join("server.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
        let not_a_link = dir.join("not-a-link");
        std::fs::create_dir(&not_a_link).expect("a directory");
        remove_link_to(&not_a_link, &socket);
        assert!(not_a_link.is_dir(), "a directory was taken for a link");
        let other = dir.join("other");
        std::os::unix::fs::symlink(dir.join("elsewhere.sock"), &other).expect("a link");
        remove_link_to(&other, &socket);
        assert!(
            std::fs::symlink_metadata(&other).is_ok(),
            "another's link was removed"
        );
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).expect("a directory");
        let held = locked.join("app-server.sock");
        std::os::unix::fs::symlink(&socket, &held).expect("a link");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("mode");
        remove_link_to(&held, &socket);
        let kept = std::fs::symlink_metadata(&held).is_ok();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("mode");
        assert!(kept, "a link atomic may not remove was removed");
        let named = dir.join("named");
        std::os::unix::fs::symlink("server.sock", &named).expect("a relative link");
        remove_link_to(&named, &socket);
        assert!(
            std::fs::symlink_metadata(&named).is_err(),
            "the link naming it stayed"
        );
        let file = dir.join("file.sock");
        std::fs::write(&file, "no socket").expect("a file");
        remove_socket(&file);
        assert!(file.is_file(), "a file that is no socket was removed");
        remove_socket(&socket);
        assert!(
            std::fs::symlink_metadata(&socket).is_err(),
            "the socket stayed"
        );
    }

    /// The next turn's answer on `thread`, within a minute.
    async fn answer(thread: &mut HostedThread) -> String {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                match thread.next_event().await.expect("an event").msg {
                    EventMsg::TurnComplete(done) => {
                        return done.last_agent_message.expect("an answer");
                    }
                    EventMsg::Error(e) => panic!("the turn failed: {}", e.message),
                    EventMsg::TurnAborted(_) => panic!("the turn was aborted"),
                    _ => {}
                }
            }
        })
        .await
        .expect("the turn ended within a minute")
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn retained_host_fixture(
        home: &Path,
        endpoint: &ModelEndpoint,
        paths: &CodexPaths,
    ) -> (Arc<Hosted>, PathBuf) {
        let state_dir = home.join("state");
        let private = home.join("private");
        std::fs::create_dir(&state_dir).expect("socket directory");
        std::fs::create_dir(&private).expect("private directory");
        let guard = StateGuard::Deny(PrivateState {
            state_dir: state_dir.clone(),
            private,
            also: Vec::new(),
        });
        let records = retained_renderer_records(&guard, endpoint).expect("retained records");
        let server = Hosted::for_hosting(
            ServerPlan {
                paths,
                codex_home: &records,
                records: Some(&records),
                endpoint,
                instructions: Arc::new(NoHostInstructions),
                socket_dir: &state_dir,
                guard: &guard,
                project: None,
                denied: &[],
                windows_sockets_in: &records,
            },
            Hosting::Retained,
        )
        .await
        .expect("private retained app-server");
        (server, records)
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn a_retained_host_does_not_use_ambient_credentials() {
        use codex_protocol::shell_environment::OPENAI_FEDERATION_RULE_ID_ENV_VAR;
        use codex_protocol::shell_environment::OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR;
        use std::ffi::OsStr;

        const CHILD: &str = "codex::app_server::tests::retained_auth_child";
        crate::testing::on_codex_runtime(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listen for auth requests");
            let auth_url = format!("http://{}", listener.local_addr().expect("auth address"));
            let calls = Arc::new(AtomicU64::new(0));
            let requests = Arc::clone(&calls);
            let auth = tokio::spawn(async move {
                let router = axum::Router::new().fallback(move || {
                    requests.fetch_add(1, Ordering::Relaxed);
                    async { axum::http::StatusCode::UNAUTHORIZED }
                });
                axum::serve(listener, router)
                    .await
                    .expect("fake auth server");
            });

            tokio::task::spawn_blocking(move || {
                let removed: Vec<_> = PROXY_VARIABLES
                    .iter()
                    .copied()
                    .chain([
                        OPENAI_FEDERATION_RULE_ID_ENV_VAR,
                        OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR,
                        "ATOMIC_TEST_RET_AUTH_EXPECT_WORKLOAD",
                    ])
                    .collect();
                let env = [
                    (
                        codex_login::CODEX_ACCESS_TOKEN_ENV_VAR,
                        OsStr::new("at-fixture-invalid"),
                    ),
                    ("CODEX_AUTHAPI_BASE_URL", OsStr::new(&auth_url)),
                ];
                crate::testing::run_test_in_own_process_with(CHILD, &removed, &env);
                crate::testing::run_test_in_own_process_with(
                    CHILD,
                    &removed,
                    &[
                        env[0],
                        env[1],
                        (OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR, OsStr::new("")),
                        ("ATOMIC_TEST_RET_AUTH_EXPECT_WORKLOAD", OsStr::new("1")),
                    ],
                );
            })
            .await
            .expect("run isolated retained auth probes");
            assert_eq!(
                calls.load(Ordering::Relaxed),
                0,
                "auth hydration was attempted"
            );
            auth.abort();
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    #[ignore = "started by the retained host auth test with an isolated environment"]
    fn retained_auth_child() {
        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated retained home");
            let home = temp.path().canonicalize().expect("fixture home");
            let model = FakeModel::start(vec![Reply::Text("checkpoint".into())])
                .await
                .expect("fixture model");
            let endpoint = endpoint_of(&model);
            let paths = CodexPaths::without_helpers();
            let expect_workload =
                std::env::var_os("ATOMIC_TEST_RET_AUTH_EXPECT_WORKLOAD").is_some();
            assert_eq!(
                codex_login::is_workload_identity_selected(),
                expect_workload
            );
            if expect_workload {
                let config = new_config(&endpoint, &home, &home, paths.0)
                    .await
                    .expect("retained configuration");
                let Err(error) = server_auth(&endpoint, &config, Hosting::Retained).await else {
                    panic!("retained auth accepted workload identity");
                };
                assert_eq!(
                    error.to_string(),
                    "the retained Codex host cannot run with workload identity configured"
                );
                assert_eq!(model.calls(), 0);
                return;
            }
            let (server, records) = retained_host_fixture(&home, &endpoint, &paths).await;
            assert!(server.auth().auth().await.is_none());
            assert!(!server.auth().has_external_auth());
            let mut config = new_config(&endpoint, &records, &home, paths.0)
                .await
                .expect("thread configuration");
            kept_for_clients(&mut config);
            let mut source = server
                .start_thread(config, None, None, false, &[])
                .await
                .expect("source thread");
            retained_fixture_anchor(&mut source).await;
            assert_eq!(model.calls(), 1);
            assert!(
                model.headers()[0]
                    .iter()
                    .all(|(name, _)| name != "authorization")
            );
            source
                .stop(STOP_PATIENCE)
                .await
                .expect("stop retained thread");
            assert!(server.stop(STOP_PATIENCE).await);
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn retained_fixture_anchor(
        source: &mut HostedThread,
    ) -> crate::testing::RecordedForkAnchor {
        source
            .await_idle(STOP_PATIENCE)
            .await
            .expect("source ready");
        let input_id = "fixture-checkpoint-input";
        let started = source
            .client
            .lock()
            .await
            .request_fixture_input(
                "turn/start",
                json!({
                    "threadId": source.id,
                    "input": [{ "type": "text", "text": "record this checkpoint" }],
                    "clientUserMessageId": input_id,
                }),
            )
            .await
            .expect("record the source input");
        assert_eq!(answer(source).await, "checkpoint");
        source
            .flush_recorded_turn()
            .await
            .expect("flush checkpoint");
        crate::testing::RecordedForkAnchor {
            thread_id: source.id.clone(),
            turn_id: started["turn"]["id"]
                .as_str()
                .expect("checkpoint ID")
                .into(),
            input_id: input_id.into(),
        }
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn a_retained_fork_resends_the_same_grant_only_when_the_first_connection_never_sent() {
        use crate::usage::{Call, Limit, Meter, MeterError, MeterFuture, Release};

        type Handoff = (Ticket, String, String);

        #[derive(Default)]
        struct Trace {
            checks: Vec<(Handoff, bool)>,
            issued: Vec<Handoff>,
            handled: usize,
        }

        #[derive(Default)]
        struct FixtureMeter(Arc<Mutex<Trace>>);

        impl Meter for FixtureMeter {
            fn admit(&self, call: Call) -> MeterFuture<'_, Ticket> {
                Box::pin(async move {
                    Ok(Ticket {
                        request: "fixture-retained-fork:turn:0".into(),
                        attempt: 3,
                        model: call.model,
                        admitted: std::time::Instant::now(),
                        limit: Limit::default(),
                        bounded_by: None,
                        release: Release::default(),
                    })
                })
            }

            fn before_turn_dispatch<'a>(
                &'a self,
                ticket: &'a Ticket,
                thread_id: &'a str,
                input_id: &'a str,
                known_unsent_retry: bool,
            ) -> MeterFuture<'a, ()> {
                Box::pin(async move {
                    let handoff = (ticket.clone(), thread_id.to_owned(), input_id.to_owned());
                    self.0
                        .lock()
                        .expect("trace")
                        .checks
                        .push((handoff, known_unsent_retry));
                    Ok(())
                })
            }

            fn turn_dispatch_grant(
                &self,
                ticket: &Ticket,
                thread_id: &str,
                input_id: &str,
            ) -> Result<Option<TurnDispatchGrant>, MeterError> {
                let handoff = (ticket.clone(), thread_id.to_owned(), input_id.to_owned());
                self.0.lock().expect("trace").issued.push(handoff);
                let trace = self.0.clone();
                Ok(Some(Box::new(move || {
                    Box::pin(async move {
                        trace.lock().expect("trace").handled += 1;
                        Ok(())
                    })
                })))
            }

            fn settle(&self, _: Ticket, _: Outcome) -> MeterFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }

        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated fixture directory");
            let home = temp.path().canonicalize().expect("fixture home");
            let model = FakeModel::start(vec![
                Reply::Text("checkpoint".into()),
                Reply::Text("sent on the replacement".into()),
            ])
            .await
            .expect("fixture model");
            let endpoint = endpoint_of(&model);
            let paths = CodexPaths::without_helpers();
            let (server, records) = retained_host_fixture(&home, &endpoint, &paths).await;
            let mut config = new_config(&endpoint, &records, &home, paths.0)
                .await
                .expect("thread configuration");
            kept_for_clients(&mut config);
            let mut source = server
                .start_thread(config.clone(), None, None, false, &[])
                .await
                .expect("source thread");
            let anchor = retained_fixture_anchor(&mut source).await;
            let mut fork = server
                .fork_recorded(&anchor, config, None, &[], || Box::pin(async { Ok(()) }))
                .await
                .expect("open the private fork");
            assert_ne!(fork.id, source.id);
            fork.await_idle(STOP_PATIENCE).await.expect("fork ready");
            let old_connection = {
                let client = fork.client.lock().await;
                let connection = client.managed.as_ref().expect("managed client").0;
                client.cut().await;
                assert!(
                    client.closed(),
                    "the first client is closed before submission"
                );
                connection
            };
            assert_eq!(
                model.calls(),
                1,
                "only the source checkpoint called the model"
            );

            let fixture_meter = FixtureMeter::default();
            let trace = fixture_meter.0.clone();
            let meter = Metering::new(Arc::new(fixture_meter));
            let (ticket, _) = meter
                .admit(Call {
                    index: 0,
                    model: endpoint.model.clone(),
                    input_bound: None,
                    turn: true,
                    work: false,
                    longest: None,
                })
                .await
                .expect("admit the first fork turn");
            let ticket = ticket.expect("metered fixture turn");
            let (turn, traffic) = TURN_START_TRAFFIC
                .scope(Mutex::new(TurnStartTraffic::default()), async {
                    let turn = fork
                        .start_turn_metered(
                            &TurnSpec {
                                prompt: "send the recorded fork input once".into(),
                                ..TurnSpec::default()
                            },
                            &meter,
                            Some(&ticket),
                        )
                        .await
                        .expect("the proven-unsent first submission must reconnect");
                    let traffic = TURN_START_TRAFFIC.with(|traffic| {
                        std::mem::take(&mut *traffic.lock().expect("turn/start traffic"))
                    });
                    (turn, traffic)
                })
                .await;
            assert_eq!(traffic.sent, 1);
            assert!(traffic.discarded.is_none());
            assert_eq!(fork.reconnects(), 1);
            let new_connection = fork
                .client
                .lock()
                .await
                .managed
                .as_ref()
                .expect("replacement managed client")
                .0;
            assert_ne!(old_connection, new_connection);
            let input = {
                let trace = trace.lock().expect("trace");
                let [(initial, false), (retried, true)] = trace.checks.as_slice() else {
                    panic!(
                        "expected initial and exactly one known-unsent handoff: {:?}",
                        trace.checks
                    );
                };
                assert_eq!(initial, retried);
                assert_eq!(initial.0, ticket);
                assert_eq!(initial.1, fork.id);
                assert!(!initial.2.is_empty());
                assert_eq!(trace.issued.as_slice(), std::slice::from_ref(initial));
                assert_eq!(trace.handled, 1);
                initial.2.clone()
            };
            assert_eq!(answer(&mut fork).await, "sent on the replacement");
            fork.flush_recorded_turn()
                .await
                .expect("flush the first fork turn");
            let observed = server
                .observe_turn(&fork.id, &input)
                .await
                .expect("inspect the retained transcript")
                .expect("find the admitted input exactly once");
            assert_eq!(observed.input_id, input);
            assert_eq!(observed.turn_id, turn);
            assert_eq!(observed.status, HostedTurnStatus::Completed);
            assert_eq!(fork.turns(), [anchor.turn_id, turn]);
            assert_eq!(model.calls(), 2, "one provider call for the fork");
            fork.stop(STOP_PATIENCE).await.expect("stop the fork");
            source.stop(STOP_PATIENCE).await.expect("stop the source");
            assert!(server.stop(STOP_PATIENCE).await);
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn managed_send_distinguishes_rejection_from_a_lost_acknowledgment() {
        crate::testing::on_codex_runtime_with(|| async {
            let message = json!({ "method": "initialized" });
            let (writes, reader) = mpsc::channel(1);
            drop(reader);
            let error = ClientSink::Managed(writes)
                .send(&message)
                .await
                .unwrap_err();
            assert!(!error.sent, "the pump never accepted the write");

            let (writes, mut reader) = mpsc::channel(1);
            let pump = tokio::spawn(async move {
                let Some(ManagedWrite::Send(_, ack)) = reader.recv().await else {
                    panic!("missing managed write");
                };
                let _ = ack.send(Err(std::io::ErrorKind::WouldBlock.into()));
            });
            let error = ClientSink::Managed(writes)
                .send(&message)
                .await
                .unwrap_err();
            assert!(!error.sent, "the server queue refused the write");
            pump.await.unwrap();

            let (writes, mut reader) = mpsc::channel::<ManagedWrite>(1);
            let pump = tokio::spawn(async move { drop(reader.recv().await) });
            let error = ClientSink::Managed(writes)
                .send(&message)
                .await
                .unwrap_err();
            assert!(error.sent, "loss of the acknowledgment is ambiguous");
            pump.await.unwrap();
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn write_residency_fixture(root: &Path, hosting: Hosting) -> PathBuf {
        let home = residency_fixture_home(root, hosting);
        std::fs::create_dir(&home).expect("create isolated home");
        let requirements = match hosting {
            Hosting::Memory => "enforce_residency = \"us\"\n",
            Hosting::Retained => "",
        };
        std::fs::write(home.join("requirements.toml"), requirements)
            .expect("write trusted fixture requirements");
        home
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    fn residency_fixture_removed_env() -> impl Iterator<Item = &'static str> {
        use codex_protocol::shell_environment::{
            OPENAI_FEDERATION_RULE_ID_ENV_VAR, OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR,
        };

        PROXY_VARIABLES.iter().copied().chain([
            codex_login::CODEX_ACCESS_TOKEN_ENV_VAR,
            codex_login::CODEX_API_KEY_ENV_VAR,
            "OPENAI_API_KEY",
            OPENAI_FEDERATION_RULE_ID_ENV_VAR,
            OPENAI_IDENTITY_TOKEN_FILE_ENV_VAR,
            "ATOMIC_FAILPOINT",
            "ATOMIC_FAILPOINT_LOG",
            "ATOMIC_FAILPOINT_PANIC",
        ])
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn hosted_residency_follows_each_isolated_process_on_the_model_wire() {
        use codex_login::default_client::RESIDENCY_HEADER_NAME;
        use std::process::Command;

        crate::testing::on_codex_runtime(async {
            for order in [["ordinary", "retained"], ["retained", "ordinary"]] {
                let temp = tempfile::tempdir().expect("residency fixture");
                let root = temp.path().canonicalize().expect("fixture root");
                write_residency_fixture(&root, Hosting::Memory);
                write_residency_fixture(&root, Hosting::Retained);
                let mut workers = Vec::new();
                for role in order {
                    let model = FakeModel::start(
                        ["first", "second"]
                            .into_iter()
                            .map(|round| Reply::Gated {
                                file: root.join(round),
                                reply: Box::new(Reply::Text(round.into())),
                            })
                            .collect(),
                    )
                    .await
                    .expect("start local model");
                    let mut command = Command::new(std::env::current_exe().expect("test binary"));
                    command
                        .args([
                            "--ignored",
                            "--exact",
                            "codex::app_server::tests::hosted_residency_worker",
                            "--nocapture",
                        ])
                        .env("ATOMIC_TEST_RESIDENCY_ROOT", &root)
                        .env("ATOMIC_TEST_RESIDENCY_ROLE", role)
                        .env("ATOMIC_TEST_RESIDENCY_ENDPOINT", model.base_url());
                    for var in residency_fixture_removed_env() {
                        command.env_remove(var);
                    }
                    let mut worker = ForkHolder(command.spawn().expect("start hosted worker"));
                    await_residency_calls(role, &mut worker, &model, 1).await;
                    workers.push((role, worker, model));
                }
                assert_ne!(workers[0].1.0.id(), workers[1].1.0.id());
                assert!(
                    workers.iter_mut().all(|(_, worker, _)| {
                        worker.0.try_wait().expect("check worker status").is_none()
                    }),
                    "both process profiles must be live before releasing their first responses"
                );
                std::fs::write(root.join("first"), b"").expect("release first responses");
                for (role, worker, model) in &mut workers {
                    await_residency_calls(role, worker, model, 2).await;
                }
                std::fs::write(root.join("second"), b"").expect("release second responses");
                for (role, mut worker, model) in workers {
                    let status = tokio::time::timeout(START_PATIENCE, async {
                        loop {
                            if let Some(status) = worker.0.try_wait().expect("reap hosted worker") {
                                return status;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    })
                    .await
                    .unwrap_or_else(|_| panic!("{role} worker did not stop"));
                    assert!(status.success(), "{role} worker exited with {status}");
                    let headers_by_request = model.headers();
                    let requests = model.requests();
                    assert_eq!(headers_by_request.len(), 2, "{role} headers in {order:?}");
                    assert_eq!(requests.len(), 2, "{role} model calls in {order:?}");
                    let expected = if role == "ordinary" {
                        vec!["us"]
                    } else {
                        vec![]
                    };
                    for ((request, headers), round) in requests
                        .iter()
                        .zip(&headers_by_request)
                        .zip(["first", "second"])
                    {
                        assert!(
                            request["input"]
                                .to_string()
                                .contains(&format!("{role} {round} residency probe"))
                        );
                        let residency: Vec<_> = headers
                            .iter()
                            .filter(|(name, _)| name == RESIDENCY_HEADER_NAME)
                            .map(|(_, value)| value.as_str())
                            .collect();
                        assert_eq!(residency, expected, "{role} wire headers in {order:?}");
                        assert!(headers.iter().all(|(name, _)| name != "authorization"));
                    }
                }
            }
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    async fn await_residency_calls(
        role: &str,
        worker: &mut ForkHolder,
        model: &FakeModel,
        count: usize,
    ) {
        tokio::time::timeout(START_PATIENCE, async {
            loop {
                assert!(
                    worker.0.try_wait().expect("check hosted worker").is_none(),
                    "{role} worker exited before call {count}"
                );
                if model.calls() >= count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{role} worker did not make model call {count}"));
        assert_eq!(model.calls(), count, "{role} was held at call {count}");
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    #[ignore = "re-executed by the isolated residency wire test"]
    fn hosted_residency_worker() {
        crate::testing::on_codex_runtime_with(|| async {
            let root = PathBuf::from(std::env::var_os("ATOMIC_TEST_RESIDENCY_ROOT").expect("root"));
            RESIDENCY_FIXTURE_ROOT
                .set(root.clone())
                .expect("one residency fixture per process");
            let endpoint = ModelEndpoint {
                base_url: std::env::var("ATOMIC_TEST_RESIDENCY_ENDPOINT").expect("local endpoint"),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            };
            let paths = CodexPaths::without_helpers();
            let role = std::env::var("ATOMIC_TEST_RESIDENCY_ROLE").expect("host role");
            let hosting = match role.as_str() {
                "ordinary" => Hosting::Memory,
                "retained" => Hosting::Retained,
                _ => panic!("unknown hosted role {role}"),
            };
            let home = residency_fixture_home(&root, hosting);
            let (server, codex_home) = match hosting {
                Hosting::Memory => (hosted_at(&home, &endpoint).await, home.clone()),
                Hosting::Retained => retained_host_fixture(&home, &endpoint, &paths).await,
            };
            assert_eq!(server.socket_paths().is_some(), role == "ordinary");
            assert!(server.auth().auth().await.is_none());
            assert!(!server.auth().has_external_auth());
            let mut config = new_config(&endpoint, &codex_home, &home, paths.0)
                .await
                .expect("turn config");
            kept_for_clients(&mut config);
            let mut previous_connection = None;
            for round in ["first", "second"] {
                let mut thread = server
                    .start_thread(config.clone(), None, None, false, &[])
                    .await
                    .expect("initialize a real hosted client");
                if role == "retained" {
                    let client = thread.client.lock().await;
                    let connection = client.managed.as_ref().expect("managed connection").0;
                    assert_ne!(previous_connection.replace(connection), Some(connection));
                }
                thread
                    .start_turn(&TurnSpec {
                        prompt: format!("{role} {round} residency probe"),
                        ..TurnSpec::default()
                    })
                    .await
                    .expect("send one hosted model turn");
                assert_eq!(answer(&mut thread).await, round);
                thread
                    .stop(STOP_PATIENCE)
                    .await
                    .expect("stop hosted thread");
                thread.client.lock().await.cut().await;
            }
            assert!(server.stop(STOP_PATIENCE).await);
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn ordinary_http_residency_survives_the_managed_host_lifecycle_in_one_process() {
        let removed: Vec<_> = residency_fixture_removed_env().collect();
        crate::testing::run_test_in_own_process_with(
            "codex::app_server::tests::coexisting_residency_worker",
            &removed,
            &[],
        );
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    #[ignore = "run in its own process because Codex residency is process-wide"]
    fn coexisting_residency_worker() {
        async fn probe(thread: &mut HostedThread, model: &FakeModel, phase: &str) {
            use codex_login::default_client::RESIDENCY_HEADER_NAME;

            let index = model.calls();
            let prompt = format!("ordinary residency probe {phase}");
            thread
                .await_idle(STOP_PATIENCE)
                .await
                .expect("ordinary thread idle");
            thread
                .start_turn(&TurnSpec {
                    prompt: prompt.clone(),
                    ..TurnSpec::default()
                })
                .await
                .expect("use the existing ordinary client");
            assert_eq!(answer(thread).await, "received");
            assert_eq!(thread.reconnects(), 0, "ordinary client changed {phase}");
            assert_eq!(model.calls(), index + 1, "one ordinary HTTP call {phase}");
            assert!(
                model.requests()[index]["input"]
                    .to_string()
                    .contains(&prompt)
            );
            let headers = model.headers();
            let residency: Vec<_> = headers[index]
                .iter()
                .filter(|(name, _)| name == RESIDENCY_HEADER_NAME)
                .map(|(_, value)| value.as_str())
                .collect();
            assert_eq!(residency, ["us"], "ordinary wire residency {phase}");
            assert!(
                headers[index]
                    .iter()
                    .all(|(name, _)| name != "authorization")
            );
        }

        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated coexisting hosts");
            let root = temp.path().canonicalize().expect("fixture root");
            RESIDENCY_FIXTURE_ROOT
                .set(root.clone())
                .expect("one residency fixture per process");
            let ordinary_home = write_residency_fixture(&root, Hosting::Memory);
            let retained_home = write_residency_fixture(&root, Hosting::Retained);
            let ordinary_model = FakeModel::start(vec![Reply::Text("received".into()); 5])
                .await
                .expect("ordinary loopback model");
            let ordinary = hosted(&ordinary_home, &ordinary_model).await;
            assert!(!ordinary.auth().has_external_auth());
            assert!(ordinary.auth().auth().await.is_none());
            let mut config = new_config(
                &endpoint_of(&ordinary_model),
                &ordinary_home,
                &ordinary_home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("ordinary turn configuration");
            kept_for_clients(&mut config);
            let mut thread = ordinary
                .start_thread(config, None, None, false, &[])
                .await
                .expect("initialize the ordinary socket");
            assert!(!thread.client.lock().await.is_managed());
            probe(&mut thread, &ordinary_model, "before managed startup").await;

            let retained_model = FakeModel::start(Vec::new())
                .await
                .expect("retained loopback");
            let (retained, _) = retained_host_fixture(
                &retained_home,
                &endpoint_of(&retained_model),
                &CodexPaths::without_helpers(),
            )
            .await;
            assert!(retained.socket_paths().is_none());
            assert!(!retained.auth().has_external_auth());
            assert!(retained.auth().auth().await.is_none());
            probe(&mut thread, &ordinary_model, "after managed startup").await;

            let mut previous = None;
            for phase in ["after managed initialize", "after managed reconnect"] {
                let client = retained
                    .connect(Answers::Refuse)
                    .await
                    .expect("managed initialize");
                let connection = client.managed.as_ref().expect("managed connection").0;
                assert_ne!(previous.replace(connection), Some(connection));
                probe(&mut thread, &ordinary_model, phase).await;
                client.cut().await;
                assert!(client.closed());
            }
            assert!(retained.stop(STOP_PATIENCE).await);
            assert_eq!(retained_model.calls(), 0);
            probe(&mut thread, &ordinary_model, "after managed shutdown").await;
            thread
                .stop(STOP_PATIENCE)
                .await
                .expect("stop ordinary thread");
            assert!(ordinary.stop(STOP_PATIENCE).await);
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn a_retained_host_exposes_no_ordinary_socket() {
        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated fixture directory");
            let home = temp.path().canonicalize().expect("fixture home");
            let model = FakeModel::start(Vec::new()).await.expect("fixture model");
            let endpoint = endpoint_of(&model);
            let paths = CodexPaths::without_helpers();
            let (server, _) = retained_host_fixture(&home, &endpoint, &paths).await;
            assert!(server.running(), "the retained Codex host is running");
            let client = server
                .connect(Answers::Refuse)
                .await
                .expect("open the embedded retained connection");
            let listed = client
                .request("thread/loaded/list", json!({}))
                .await
                .expect("the retained Codex server handles normal RPCs");
            assert_eq!(listed["data"], json!([]));
            let entries: Vec<_> = std::fs::read_dir(home.join("state"))
                .expect("read the retained socket directory")
                .map(|entry| entry.expect("read socket directory entry").file_name())
                .filter(|name| {
                    name.to_string_lossy().starts_with(SOCKET_PREFIX) || name == APP_SERVER_LINK
                })
                .collect();
            drop(client);
            assert!(server.stop(STOP_PATIENCE).await);
            assert!(
                entries.is_empty(),
                "ordinary Codex sockets were visible while the retained host ran: {entries:?}"
            );
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn a_retained_host_handles_only_the_granted_request() {
        async fn assert_denied(client: &Client, method: &str, params: Value, reason: &str) {
            // Validate the body with the pinned protocol before sending it.
            let request: ClientRequest = serde_json::from_value(json!({
                "id": 1, "method": method, "params": &params,
            }))
            .unwrap_or_else(|error| panic!("invalid fixture request for {method}: {error}"));
            assert_eq!(request.method_name(), method);
            let Err(error) = client.request(method, params).await else {
                panic!("{method} succeeded without a grant");
            };
            let error = error.to_string();
            let prefix = format!("{method} failed: ");
            let failure = error
                .strip_prefix(prefix.as_str())
                .unwrap_or_else(|| panic!("{method} did not return an RPC error: {error}"));
            let failure: Value = serde_json::from_str(failure).expect("server RPC error");
            assert_eq!(failure["code"], -32600, "{method}: {failure}");
            assert_eq!(failure["message"], reason, "{method}: {failure}");
        }

        const UNAVAILABLE: &str = "request is unavailable on managed local transport";
        const NO_GRANT: &str = "the retained Codex request has no Atomic grant";

        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated fixture directory");
            let home = temp.path().canonicalize().expect("fixture home");
            let release = home.join("finish-authorized-turn");
            let model = FakeModel::start(vec![Reply::Gated {
                file: release.clone(),
                reply: Box::new(Reply::Text("authorized".into())),
            }])
            .await
            .expect("fixture model");
            let endpoint = endpoint_of(&model);
            let paths = CodexPaths::without_helpers();
            let (server, records) = retained_host_fixture(&home, &endpoint, &paths).await;
            let mut config = new_config(&endpoint, &records, &home, paths.0)
                .await
                .expect("thread configuration");
            kept_for_clients(&mut config);
            let mut thread = server
                .start_thread(config, None, None, false, &[])
                .await
                .expect("source thread");
            let previous = server
                .connect(Answers::Refuse)
                .await
                .expect("previous client");
            let current = server
                .connect(Answers::Refuse)
                .await
                .expect("current client");
            let params = json!({
                "threadId": thread.id,
                "input": [{ "type": "text", "text": "the reserved input" }],
                "clientUserMessageId": "the-reserved-input",
            });
            let same_call = current.next.load(Ordering::Relaxed);
            assert_eq!(same_call, previous.next.load(Ordering::Relaxed));
            let refused = previous
                .request_managed(
                    "turn/start",
                    params.clone(),
                    ManagedPermit::Turn(Box::new(|| {
                        Box::pin(async {
                            Err(crate::usage::MeterError::Store("stale graph claim".into()))
                        })
                    })),
                )
                .await
                .expect_err("stale claim is refused at handling");
            assert!(format!("{refused:#}").contains("stale graph claim"));
            assert_denied(&previous, "turn/start", params.clone(), NO_GRANT).await;
            assert_eq!(model.calls(), 0);
            let started = current
                .request_managed(
                    "turn/start",
                    params.clone(),
                    ManagedPermit::Turn(Box::new(|| Box::pin(async { Ok(()) }))),
                )
                .await
                .expect("current claim is accepted");
            let turn = started["turn"]["id"].as_str().expect("accepted turn id");
            assert_eq!(started["turn"]["status"], "inProgress");
            tokio::time::timeout(STOP_PATIENCE, async {
                while model.calls() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the authorized turn reached the gated provider");
            assert_eq!(model.calls(), 1);
            thread
                .flush_recorded_turn()
                .await
                .expect("flush the active turn's input");
            let rollout = thread
                .thread
                .rollout_path()
                .expect("local retained rollout");
            assert!(rollout.starts_with(&records));
            let active = std::fs::read(&rollout).expect("read active turn transcript");
            assert!(!active.is_empty());
            let steer_input = "ungranted-steer-input";
            for (method, body, reason) in [
                (
                    "turn/interrupt",
                    json!({ "threadId": thread.id, "turnId": turn }),
                    UNAVAILABLE,
                ),
                (
                    "turn/steer",
                    json!({
                        "threadId": thread.id,
                        "expectedTurnId": turn,
                        "input": [{ "type": "text", "text": "the ungranted steer" }],
                        "clientUserMessageId": steer_input,
                    }),
                    NO_GRANT,
                ),
                (
                    "turn/settings/update",
                    json!({ "threadId": thread.id, "turnId": turn, "model": "gpt-5.4" }),
                    UNAVAILABLE,
                ),
            ] {
                assert_denied(&previous, method, body, reason).await;
            }
            thread
                .flush_recorded_turn()
                .await
                .expect("flush after the refused turn mutations");
            assert_eq!(
                std::fs::read(&rollout).expect("read active transcript"),
                active
            );
            assert_eq!(
                model.calls(),
                1,
                "only the granted turn reached the provider"
            );

            std::fs::write(release, b"").expect("finish the granted turn");
            assert_eq!(answer(&mut thread).await, "authorized");
            thread
                .await_idle(STOP_PATIENCE)
                .await
                .expect("turn completed");
            thread
                .flush_recorded_turn()
                .await
                .expect("flush the completed turn");
            assert_eq!(model.calls(), 1);

            let read = json!({ "threadId": thread.id, "includeTurns": true });
            let before = current
                .request("thread/read", read.clone())
                .await
                .expect("read the completed thread");
            assert_eq!(before["thread"]["id"], thread.id);
            assert_eq!(thread.thread.config_snapshot().await.model, endpoint.model);
            let transcript = std::fs::read(&rollout).expect("read completed transcript");
            assert_denied(&current, "turn/start", params, NO_GRANT).await;
            for (method, body, reason) in [
                (
                    "thread/archive",
                    json!({ "threadId": thread.id }),
                    UNAVAILABLE,
                ),
                (
                    "thread/unarchive",
                    json!({ "threadId": thread.id }),
                    UNAVAILABLE,
                ),
                (
                    "thread/delete",
                    json!({ "threadId": thread.id }),
                    UNAVAILABLE,
                ),
                (
                    "thread/revert",
                    json!({ "threadId": thread.id, "beforeTurnId": turn }),
                    UNAVAILABLE,
                ),
                (
                    "thread/inject_items",
                    json!({
                        "threadId": thread.id,
                        "items": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": "ungranted history" }],
                        }],
                    }),
                    UNAVAILABLE,
                ),
                (
                    "thread/settings/update",
                    json!({ "threadId": thread.id, "model": "gpt-5.4" }),
                    UNAVAILABLE,
                ),
                (
                    "thread/name/set",
                    json!({ "threadId": thread.id, "name": "ungranted name" }),
                    NO_GRANT,
                ),
                (
                    "thread/fork",
                    json!({ "threadId": thread.id, "lastTurnId": turn }),
                    UNAVAILABLE,
                ),
                ("thread/resume", json!({ "threadId": thread.id }), NO_GRANT),
            ] {
                assert_denied(&previous, method, body, reason).await;
            }
            thread
                .flush_recorded_turn()
                .await
                .expect("flush after the refused thread mutations");
            assert_eq!(thread.thread.config_snapshot().await.model, endpoint.model);
            assert_eq!(
                current
                    .request("thread/read", read)
                    .await
                    .expect("read the same thread"),
                before
            );
            let listed = current
                .request("thread/loaded/list", json!({}))
                .await
                .expect("list the retained threads");
            assert_eq!(listed["data"], json!([thread.id]));
            assert_eq!(
                std::fs::read(&rollout).expect("read the unchanged completed transcript"),
                transcript
            );
            let observed = server
                .observe_turn(&thread.id, "the-reserved-input")
                .await
                .expect("read the retained turn")
                .expect("find its one exact input");
            assert_eq!(turn, observed.turn_id);
            assert_eq!(observed.status, HostedTurnStatus::Completed);
            assert!(
                server
                    .observe_turn(&thread.id, steer_input)
                    .await
                    .expect("look for the refused steer")
                    .is_none()
            );
            assert_eq!(model.calls(), 1);
            thread.stop(STOP_PATIENCE).await.expect("stop thread");
            drop(previous);
            drop(current);
            assert!(server.stop(STOP_PATIENCE).await);
        });
    }

    #[cfg(all(unix, feature = "cold-retry-spike"))]
    #[test]
    fn a_retained_fork_recovers_its_first_turn_after_the_start_reply_is_lost() {
        crate::testing::on_codex_runtime_with(|| async {
            let temp = tempfile::tempdir().expect("isolated fixture directory");
            let home = temp.path().canonicalize().expect("fixture home");
            let steer_gate = home.join("allow-steered-turn");
            let model = FakeModel::start(vec![
                Reply::Text("checkpoint".into()),
                Reply::Text("recovered".into()),
                Reply::Text("foreign".into()),
                Reply::Text("matching".into()),
                Reply::Gated {
                    file: steer_gate.clone(),
                    reply: Box::new(Reply::Text("before the steer".into())),
                },
                Reply::Text("after the steer".into()),
            ])
            .await
            .expect("fixture model");
            let endpoint = endpoint_of(&model);
            let paths = CodexPaths::without_helpers();
            let (server, records) = retained_host_fixture(&home, &endpoint, &paths).await;
            let mut config = new_config(&endpoint, &records, &home, paths.0)
                .await
                .expect("thread configuration");
            kept_for_clients(&mut config);
            let mut source = server
                .start_thread(config.clone(), None, None, false, &[])
                .await
                .expect("source thread");
            let spec = |prompt: &str| TurnSpec {
                prompt: prompt.into(),
                ..TurnSpec::default()
            };
            let anchor = retained_fixture_anchor(&mut source).await;
            let mut fork = server
                .fork_recorded(&anchor, config.clone(), None, &[], || {
                    Box::pin(async { Ok(()) })
                })
                .await
                .expect("fork at the exact private checkpoint");
            assert_ne!(fork.id, source.id);
            fork.await_idle(STOP_PATIENCE).await.expect("fork ready");
            fork.client
                .lock()
                .await
                .cut_after_send
                .store(true, Ordering::SeqCst);
            let prompt = "run the first turn of this fork";
            let (retry, traffic) = TURN_START_TRAFFIC
                .scope(Mutex::new(TurnStartTraffic::default()), async {
                    let retry = fork
                        .start_turn(&spec(prompt))
                        .await
                        .expect("reconcile the accepted start after its reply is lost");
                    let traffic = TURN_START_TRAFFIC.with(|traffic| {
                        std::mem::take(&mut *traffic.lock().expect("turn/start traffic"))
                    });
                    (retry, traffic)
                })
                .await;
            let (input, discarded_reply) = traffic.discarded.expect("accepted reply was discarded");
            assert_eq!(traffic.sent, 1, "no resend on the replacement socket");
            assert_eq!(fork.reconnects(), 1);
            assert_eq!(discarded_reply["turn"]["id"], retry);
            assert_eq!(answer(&mut fork).await, "recovered");
            fork.flush_recorded_turn().await.expect("flush the retry");
            let observed = server
                .observe_turn(&fork.id, input.as_str().expect("exact clientUserMessageId"))
                .await
                .expect("inspect the retained transcript")
                .expect("find the input once");
            assert_eq!(observed.status, HostedTurnStatus::Completed);
            assert_eq!(observed.turn_id, retry);
            let known = [anchor.turn_id.clone(), retry];
            assert_eq!(fork.turns(), known);
            assert_eq!(model.calls(), 2, "one model call for each input");

            // An independent socket submits the same text. First only a
            // foreign ID is visible. Then the requested ID is also visible,
            // but the two unknown turns still make reconciliation ambiguous.
            let other = server
                .connect(Answers::Refuse)
                .await
                .expect("independent fixture client");
            let expected_input = "fixture-matching-input";
            for (input, reply, unknown) in [
                ("fixture-foreign-input", "foreign", 1),
                (expected_input, "matching", 2),
            ] {
                fork.await_idle(STOP_PATIENCE).await.expect("fork ready");
                let started = other
                    .request_fixture_input(
                        "turn/start",
                        json!({
                            "threadId": fork.id,
                            "input": [{ "type": "text", "text": prompt }],
                            "clientUserMessageId": input,
                        }),
                    )
                    .await
                    .expect("independent client sends a turn");
                assert_eq!(answer(&mut fork).await, reply);
                fork.flush_recorded_turn()
                    .await
                    .expect("flush outside input");
                let observed = server
                    .observe_turn(&fork.id, input)
                    .await
                    .expect("inspect the retained transcript")
                    .expect("find the outside input");
                assert_eq!(started["turn"]["id"], observed.turn_id);
                let client = fork.client.lock().await;
                let refused = fork
                    .started_unanswered(&client, expected_input)
                    .await
                    .expect_err("an unknown input or an ambiguous set of turns must be refused");
                assert_eq!(
                    refused.to_string(),
                    format!(
                        "the thread has {unknown} turn(s) atomic did not start, and none is taken for the one it sent"
                    )
                );
                assert_eq!(fork.turns(), known);
            }
            assert_eq!(model.calls(), 4);
            fork.stop(STOP_PATIENCE).await.expect("stop the fork");

            // A fresh sibling has only one unknown turn. Discard its accepted
            // start reply, then steer that exact active turn with the same ID
            // before letting the provider complete it.
            let mut sibling = server
                .fork_recorded(&anchor, config, None, &[], || Box::pin(async { Ok(()) }))
                .await
                .expect("fork a sibling at the recorded checkpoint");
            sibling
                .await_idle(STOP_PATIENCE)
                .await
                .expect("sibling ready");
            let duplicate = thread_key().expect("fixture client input ID");
            let accepted = TURN_START_TRAFFIC
                .scope(Mutex::new(TurnStartTraffic::default()), async {
                    let client = sibling.client.lock().await;
                    client.cut_after_send.store(true, Ordering::SeqCst);
                    let lost = client
                        .request_fixture_input(
                            "turn/start",
                            json!({
                                "threadId": sibling.id,
                                "input": [{ "type": "text", "text": "start the gated turn" }],
                                "clientUserMessageId": duplicate,
                            }),
                        )
                        .await
                        .expect_err("discard the accepted start reply");
                    assert_eq!(gone(&lost), Some(true));
                    TURN_START_TRAFFIC.with(|traffic| {
                        let mut traffic = traffic.lock().expect("turn/start traffic");
                        assert_eq!(traffic.sent, 1);
                        let (sent_id, reply) = traffic.discarded.take().expect("accepted reply");
                        assert_eq!(sent_id, duplicate);
                        reply["turn"]["id"]
                            .as_str()
                            .expect("accepted turn ID")
                            .to_owned()
                    })
                })
                .await;
            tokio::time::timeout(STOP_PATIENCE, async {
                while model.calls() < 5 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("first model call of the sibling turn is gated");
            let steered = other
                .request_fixture_input(
                    "turn/steer",
                    json!({
                        "threadId": sibling.id,
                        "expectedTurnId": accepted,
                        "input": [{ "type": "text", "text": "steer the same turn" }],
                        "clientUserMessageId": duplicate,
                    }),
                )
                .await
                .expect("Codex accepts the steer on the same turn");
            assert_eq!(steered["turnId"], accepted);
            std::fs::write(steer_gate, []).expect("release the gated model call");
            assert_eq!(answer(&mut sibling).await, "after the steer");
            sibling
                .flush_recorded_turn()
                .await
                .expect("flush steered turn");
            let read = other
                .request(
                    "thread/read",
                    json!({ "threadId": sibling.id, "includeTurns": true }),
                )
                .await
                .expect("read the retained sibling transcript");
            let [inherited, new] = read["thread"]["turns"]
                .as_array()
                .expect("sibling turns")
                .as_slice()
            else {
                panic!("expected the checkpoint and exactly one new turn: {read}");
            };
            assert_eq!(inherited["id"], anchor.turn_id);
            assert_eq!(new["id"], accepted);
            assert_eq!(
                new["items"]
                    .as_array()
                    .expect("new turn items")
                    .iter()
                    .filter(|item| is_client_input(item, &duplicate))
                    .count(),
                2,
                "both messages carry the exact input ID in the same turn"
            );
            let mut client = sibling.client.lock().await;
            sibling
                .reconnect(&mut client)
                .await
                .expect("reconnect after lost reply");
            let refused = sibling
                .started_unanswered(&client, &duplicate)
                .await
                .expect_err("two messages in one turn do not prove an unambiguous start");
            assert_eq!(
                refused.to_string(),
                "more than one hosted Codex message matches the recorded input"
            );
            assert_eq!(sibling.turns(), [anchor.turn_id]);
            assert_eq!(model.calls(), 6, "steer uses two samples in the same turn");
            drop(client);
            sibling.stop(STOP_PATIENCE).await.expect("stop the sibling");
            source.stop(STOP_PATIENCE).await.expect("stop the source");
            assert!(server.stop(STOP_PATIENCE).await);
        });
    }

    /// atomic's connection for a thread, cut while the thread's turn waits
    /// on the model, or cut once a request is sent and before its answer,
    /// is made again, and nothing is lost: the turn's answer still arrives,
    /// a read whose answer was lost is asked again, a `turn/start` sent on a
    /// connection that had closed is sent on a new one, one whose answer
    /// was lost is found on the server and not sent again, and the thread,
    /// which no client followed while its turn ended, is still there to
    /// follow. atomic's view of the thread's turns is what `thread/read`
    /// gives, and the model is asked once for each turn.
    #[test]
    fn a_connection_cut_mid_turn_is_made_again_and_loses_nothing() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("cut");
            let gate = home.join("gate");
            let model = FakeModel::start(vec![
                Reply::Gated {
                    file: gate.clone(),
                    reply: Box::new(Reply::Text("first".into())),
                },
                Reply::Text("second".into()),
                Reply::Text("third".into()),
            ])
            .await
            .expect("fake model");
            let hosted = hosted(&home, &model).await;
            let endpoint = endpoint_of(&model);
            let mut config = new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0)
                .await
                .expect("config");
            kept_for_clients(&mut config);
            let mut thread = hosted
                .start_thread(config, None, None, false, &[])
                .await
                .expect("a thread");
            let spec = |prompt: &str| TurnSpec {
                prompt: prompt.into(),
                ..TurnSpec::default()
            };
            thread
                .await_idle(Duration::from_secs(10))
                .await
                .expect("idle");
            let first = thread
                .start_turn(&spec("one"))
                .await
                .expect("the first turn");
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while model.calls() == 0 {
                assert!(
                    std::time::Instant::now() < until,
                    "the turn never asked the model"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            thread.client.lock().await.cut().await;
            std::fs::write(&gate, "").expect("open the gate");
            assert_eq!(answer(&mut thread).await, "first");
            // A read whose answer is lost is asked again.
            thread
                .client
                .lock()
                .await
                .cut_after_send
                .store(true, Ordering::SeqCst);
            thread
                .await_idle(Duration::from_secs(10))
                .await
                .expect("idle, read on a connection made again");
            assert_eq!(thread.reconnects(), 1);
            let other = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("another client");
            // A turn sent on a connection that had closed goes on a new one.
            thread.client.lock().await.cut().await;
            let second = thread
                .start_turn(&spec("two"))
                .await
                .expect("the second turn, sent anew");
            assert_eq!(answer(&mut thread).await, "second");
            assert_eq!(thread.reconnects(), 2);
            // A turn whose answer is lost is found, not sent again.
            thread
                .await_idle(Duration::from_secs(10))
                .await
                .expect("idle");
            thread
                .client
                .lock()
                .await
                .cut_after_send
                .store(true, Ordering::SeqCst);
            let third = thread
                .start_turn(&spec("three"))
                .await
                .expect("the third turn, found");
            assert_eq!(answer(&mut thread).await, "third");
            assert_eq!(thread.reconnects(), 3);
            assert_eq!(model.calls(), 3, "a turn was sent again");
            let read = other
                .request(
                    "thread/read",
                    json!({ "threadId": thread.id, "includeTurns": true }),
                )
                .await
                .expect("the thread, read by another client");
            let turns: Vec<String> = read["thread"]["turns"]
                .as_array()
                .expect("turns")
                .iter()
                .map(|turn| turn["id"].as_str().expect("an id").to_owned())
                .collect();
            assert_eq!(turns, vec![first, second, third], "{read}");
            assert_eq!(thread.turns(), turns, "atomic's view of the thread");
            thread.stop(STOP_PATIENCE).await.expect("stop the thread");
        });
    }

    /// A turn another client started is never taken for the one atomic sent
    /// whose answer was lost, even with the same input: atomic finds no turn
    /// under the id it gave its own, and says so.
    #[test]
    fn a_turn_atomic_did_not_send_is_not_taken_for_its_own() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("foreign-turn");
            let model = FakeModel::start(vec![Reply::Text("theirs".into())])
                .await
                .expect("fake model");
            let hosted = hosted(&home, &model).await;
            let endpoint = endpoint_of(&model);
            let mut config = new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0)
                .await
                .expect("config");
            kept_for_clients(&mut config);
            let mut thread = hosted
                .start_thread(config, None, None, false, &[])
                .await
                .expect("a thread");
            let other = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("another client");
            other
                .request(
                    "turn/start",
                    json!({
                        "threadId": thread.id,
                        "input": [{ "type": "text", "text": "Do the step." }],
                        "clientUserMessageId": "someone-elses",
                    }),
                )
                .await
                .expect("another client's turn");
            assert_eq!(answer(&mut thread).await, "theirs");
            let client = thread.client.lock().await;
            // The same input as atomic's would be, under an id that is not.
            let found = thread.started_unanswered(&client, "atomics-own").await;
            let error = found.expect_err("another client's turn was taken for atomic's");
            assert!(
                format!("{error:#}").contains("turn(s) atomic did not start"),
                "{error:#}"
            );
            drop(client);
            thread.stop(STOP_PATIENCE).await.expect("stop the thread");
        });
    }

    /// atomic's connection made again follows the thread again, so the
    /// server keeps it loaded however long it is idle: here one that would
    /// be unloaded a second after no client follows it.
    #[test]
    fn a_connection_made_again_follows_its_thread() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("follow-again");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let endpoint = endpoint_of(&model);
            let mut config = new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0)
                .await
                .expect("config");
            kept_for_clients(&mut config);
            config.thread_unload_delay = Duration::from_secs(1);
            let mut thread = hosted
                .start_thread(config, None, None, false, &[])
                .await
                .expect("a thread");
            thread.client.lock().await.cut().await;
            thread
                .await_idle(Duration::from_secs(10))
                .await
                .expect("idle, read on a connection made again");
            tokio::time::sleep(Duration::from_secs(3)).await;
            let other = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("another client");
            let loaded = other
                .request("thread/loaded/list", json!({}))
                .await
                .expect("the loaded threads");
            assert!(
                loaded["data"].to_string().contains(&thread.id),
                "the thread was unloaded: {loaded}"
            );
            thread.stop(STOP_PATIENCE).await.expect("stop the thread");
        });
    }

    /// A server stops when the runtime that started it ends, as it did when
    /// it ran on that runtime: nothing answers at its socket afterwards.
    #[test]
    fn a_server_stops_with_the_runtime_that_started_it() {
        let home = scratch("stops-with");
        let started = Arc::new(Mutex::new(None));
        let keep = Arc::clone(&started);
        crate::testing::on_codex_runtime(async move {
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            *keep.lock().expect("started") =
                Some((hosted.socket().to_path_buf(), Arc::clone(&hosted.runtime)));
        });
        let (socket, runtime) = started.lock().expect("started").take().expect("a server");
        let thread = runtime.thread.lock().expect("server thread").take();
        let thread = thread.expect("its thread");
        let until = std::time::Instant::now() + Duration::from_secs(30);
        while !thread.is_finished() {
            assert!(
                std::time::Instant::now() < until,
                "the server's runtime ran on after the runtime that started it"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        thread.join().expect("its thread ended");
        crate::testing::on_codex_runtime(async move {
            let connected = codex_uds::UnixStream::connect(&socket).await;
            assert!(connected.is_err(), "something answers at the socket");
        });
    }

    /// A server as a project's process hosts it, for a project whose state
    /// is under `dir`: its Codex home, private state and a credential place
    /// denied, and a project directory.
    async fn hosted_denying(dir: &Path, model: &FakeModel) -> Arc<Hosted> {
        for sub in [
            "state/codex",
            "state/records",
            "private",
            "secrets",
            "project",
        ] {
            std::fs::create_dir_all(dir.join(sub)).expect("a directory");
        }
        let endpoint = ModelEndpoint {
            base_url: model.base_url(),
            model: "synthetic".into(),
            api_key_env: None,
            sign_in: None,
        };
        let paths = CodexPaths::without_helpers();
        let guard = StateGuard::Deny(PrivateState {
            state_dir: dir.join("state"),
            private: dir.join("private"),
            also: vec![dir.join("secrets")],
        });
        Hosted::for_plan(ServerPlan {
            paths: &paths,
            codex_home: &dir.join("state/codex"),
            records: Some(&dir.join("state/records")),
            endpoint: &endpoint,
            instructions: Arc::new(NoHostInstructions),
            socket_dir: &dir.join("state"),
            windows_sockets_in: &dir.join("state"),
            guard: &guard,
            project: None,
            denied: &[],
        })
        .await
        .expect("a hosted app-server")
    }

    #[cfg(unix)]
    #[test]
    fn the_server_advertises_its_socket_in_the_project_state_directory() {
        crate::testing::on_codex_runtime(async {
            let dir = tempfile::tempdir().expect("fixture directory");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let server = hosted_denying(dir.path(), &model).await;
            let state = dir.path().join("state");
            assert!(server.stop(STOP_PATIENCE).await, "the server stopped");
            assert_eq!(server.advertised_socket().parent(), Some(state.as_path()));
        });
    }

    /// A server started knowing no project directory refuses a thread
    /// another client starts there, before it starts.
    #[test]
    fn a_thread_another_client_starts_is_refused_where_it_cannot_be_built() {
        crate::testing::on_codex_runtime(async {
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let dir = scratch("keyless-no-project");
            let hosted = hosted_denying(&dir, &model).await;
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let refused = client
                .request("thread/start", json!({ "ephemeral": true }))
                .await
                .expect_err("refused");
            let why = format!("{refused:#}");
            assert!(
                why.contains(&format!(
                    "{KEYLESS_REFUSED}: this app-server was started knowing no project \
                     directory for a session to work in"
                )),
                "{why}"
            );
            let loaded = client
                .request("thread/loaded/list", json!({}))
                .await
                .expect("loaded threads");
            assert_eq!(loaded["data"], json!([]), "no thread was started");
        });
    }

    /// A session works in the directory its request names only when that
    /// resolves to a directory inside the project; anything else, a relative
    /// path, a directory outside, a link inside that leads outside, a file
    /// or nothing, puts it in the project's root.
    #[cfg(unix)]
    #[test]
    fn a_session_works_inside_the_project_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("session-dir");
        let project = dir.join("project");
        std::fs::create_dir_all(project.join("src")).expect("a directory");
        std::fs::create_dir_all(dir.join("outside")).expect("a directory");
        std::fs::write(project.join("file"), "").expect("a file");
        std::os::unix::fs::symlink(dir.join("outside"), project.join("out")).expect("a link");
        let root = std::fs::canonicalize(&project).expect("the root");
        let src = project.join("src");
        assert_eq!(
            session_dir(&project, src.to_str()).expect("resolved"),
            root.join("src")
        );
        for asked in [
            Some("src".to_owned()),
            Some(dir.join("outside").display().to_string()),
            Some(project.join("out").display().to_string()),
            Some(project.join("file").display().to_string()),
            Some(project.join("gone").display().to_string()),
            None,
        ] {
            assert_eq!(
                session_dir(&project, asked.as_deref()).expect("resolved"),
                root,
                "{asked:?}"
            );
        }
        // What cannot be resolved for another reason than not being there
        // refuses the session: a link to itself, a directory below one
        // atomic may not search, and a project root that is gone.
        std::os::unix::fs::symlink(project.join("loop"), project.join("loop")).expect("a link");
        let refused = session_dir(&project, project.join("loop").to_str()).expect_err("a loop");
        assert!(
            format!("{refused:#}").contains("resolve the session's directory"),
            "{refused:#}"
        );
        let shut = project.join("shut");
        std::fs::create_dir_all(shut.join("in")).expect("a directory");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).expect("mode");
        let refused = session_dir(&project, shut.join("in").to_str());
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let refused = refused.expect_err("a directory atomic may not search");
        assert!(
            format!("{refused:#}").contains("Permission denied"),
            "{refused:#}"
        );
        let refused = session_dir(&dir.join("no-project"), None).expect_err("no root");
        assert!(
            format!("{refused:#}").contains("resolve the project's root"),
            "{refused:#}"
        );
    }

    /// A session's configuration, as atomic builds it for a thread another
    /// client starts: workspace-write in the directory asked for inside the
    /// project, no network, approvals asked of the person, what atoms'
    /// commands are denied denied, the project's model unless the request
    /// names one, and the request's reasoning effort; whatever sandbox and
    /// approvals the request asks for. A request naming another model
    /// provider is refused.
    #[test]
    fn a_session_is_configured_as_atomic_decides() {
        use codex_protocol::permissions::{
            FileSystemAccessMode, FileSystemPath, NetworkSandboxPolicy,
        };
        crate::testing::on_codex_runtime(async {
            let dir = scratch("session-config");
            for sub in [
                "state/codex",
                "state/records",
                "private",
                "secrets",
                "project/src",
            ] {
                std::fs::create_dir_all(dir.join(sub)).expect("a directory");
            }
            let dir = std::fs::canonicalize(&dir).expect("the scratch directory");
            let plan = SessionPlan {
                paths: CodexPaths::without_helpers(),
                codex_home: dir.join("state/codex"),
                records: Some(dir.join("state/records")),
                endpoint: ModelEndpoint {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "synthetic".into(),
                    api_key_env: None,
                    sign_in: None,
                },
                guard: StateGuard::Deny(PrivateState {
                    state_dir: dir.join("state"),
                    private: dir.join("private"),
                    also: vec![dir.join("secrets")],
                }),
                project: dir.join("project"),
                denied: Vec::new(),
                temps: Mutex::new(Vec::new()),
            };
            let asked: ThreadStartParams = serde_json::from_value(json!({
                "cwd": dir.join("project/src"),
                "sandbox": "danger-full-access",
                "approvalPolicy": "never",
                "config": { "model_reasoning_effort": "high" },
            }))
            .expect("params");
            let config = session_config(&plan, &asked).await.expect("a session");
            assert_eq!(config.cwd.as_path(), dir.join("project/src").as_path());
            assert_eq!(config.model.as_deref(), Some("synthetic"));
            assert_eq!(
                config.model_reasoning_effort,
                Some(codex_protocol::openai_models::ReasoningEffort::High)
            );
            assert_eq!(
                config.permissions.approval_policy.value(),
                AskForApproval::OnRequest
            );
            let profile = config.permissions.effective_permission_profile();
            let (files, network) = profile.to_runtime_permissions();
            assert_eq!(network, NetworkSandboxPolicy::Restricted);
            assert!(
                files.can_write_local_path_with_cwd(
                    &dir.join("project/src"),
                    &dir.join("project/src")
                ),
                "it writes its directory"
            );
            assert!(
                !files
                    .can_write_local_path_with_cwd(&dir.join("project"), &dir.join("project/src")),
                "and not the rest of the project"
            );
            let denied: Vec<PathBuf> = files
                .entries
                .iter()
                .filter(|e| e.access == FileSystemAccessMode::Deny)
                .filter_map(|e| match &e.path {
                    FileSystemPath::Path { path } => Some(path.to_path_buf()),
                    _ => None,
                })
                .collect();
            for path in [
                dir.join("private"),
                dir.join("secrets"),
                dir.join("state/codex/config.toml"),
            ] {
                assert!(
                    denied.contains(&path),
                    "{} denied: {denied:?}",
                    path.display()
                );
            }
            let named: ThreadStartParams =
                serde_json::from_value(json!({ "model": "another" })).expect("params");
            let config = session_config(&plan, &named).await.expect("a session");
            assert_eq!(config.model.as_deref(), Some("another"));
            assert_eq!(config.cwd.as_path(), dir.join("project").as_path());
            let elsewhere: ThreadStartParams =
                serde_json::from_value(json!({ "modelProvider": "openai" })).expect("params");
            let refused = session_config(&plan, &elsewhere)
                .await
                .expect_err("another provider");
            assert!(
                format!("{refused:#}").contains("not on \"openai\""),
                "{refused:#}"
            );
        });
    }

    /// A scratch root a session is denied that is not there when the session
    /// starts is made, private, and denied: what an atom's workspace puts
    /// there later is denied to the session's commands too.
    #[cfg(unix)]
    #[test]
    fn a_session_makes_the_scratch_it_is_denied() {
        use codex_protocol::permissions::{FileSystemAccessMode, FileSystemPath};
        use std::os::unix::fs::PermissionsExt;
        crate::testing::on_codex_runtime(async {
            let dir = scratch("session-scratch-made");
            for sub in ["state/codex", "state/records", "private", "project"] {
                std::fs::create_dir_all(dir.join(sub)).expect("a directory");
            }
            let dir = std::fs::canonicalize(&dir).expect("the scratch directory");
            let home = dir.join("scratch-home");
            let plan = SessionPlan {
                paths: CodexPaths::with_helpers(
                    PathBuf::from("/opt/atomic"),
                    PathBuf::from("/opt/bin/codex-linux-sandbox"),
                ),
                codex_home: dir.join("state/codex"),
                records: Some(dir.join("state/records")),
                endpoint: ModelEndpoint {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "synthetic".into(),
                    api_key_env: None,
                    sign_in: None,
                },
                guard: StateGuard::Deny(PrivateState {
                    state_dir: dir.join("state"),
                    private: dir.join("private"),
                    also: Vec::new(),
                }),
                project: dir.join("project"),
                denied: vec![home.clone()],
                temps: Mutex::new(Vec::new()),
            };
            let asked: ThreadStartParams = serde_json::from_value(json!({})).expect("params");
            let config = session_config(&plan, &asked).await.expect("a session");
            let mode = std::fs::metadata(&home).expect("made").permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
            let profile = config.permissions.effective_permission_profile();
            let (files, _) = profile.to_runtime_permissions();
            let denied: Vec<PathBuf> = files
                .entries
                .iter()
                .filter(|e| e.access == FileSystemAccessMode::Deny)
                .filter_map(|e| match &e.path {
                    FileSystemPath::Path { path } => Some(path.to_path_buf()),
                    _ => None,
                })
                .collect();
            assert!(denied.contains(&home), "{denied:?}");
        });
    }

    /// The hidden threads Codex's terminal client starts to title or recap a
    /// session are refused, so their model calls are never made; the
    /// session's own threads, and side chats, start as before.
    #[test]
    fn the_clients_title_and_recap_threads_are_refused() {
        crate::testing::on_codex_runtime(async {
            let dir = scratch("session-title");
            for sub in ["state/codex", "state/records", "private", "project"] {
                std::fs::create_dir_all(dir.join(sub)).expect("a directory");
            }
            let dir = std::fs::canonicalize(&dir).expect("the scratch directory");
            let plan = SessionPlan {
                paths: CodexPaths::without_helpers(),
                codex_home: dir.join("state/codex"),
                records: Some(dir.join("state/records")),
                endpoint: ModelEndpoint {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "synthetic".into(),
                    api_key_env: None,
                    sign_in: None,
                },
                guard: StateGuard::Deny(PrivateState {
                    state_dir: dir.join("state"),
                    private: dir.join("private"),
                    also: Vec::new(),
                }),
                project: dir.join("project"),
                denied: Vec::new(),
                temps: Mutex::new(Vec::new()),
            };
            let titling = ThreadStartParams {
                thread_source: Some(codex_app_server_protocol::ThreadSource::Feature(
                    "thread_title".into(),
                )),
                ..ThreadStartParams::default()
            };
            let refused = session_config(&plan, &titling)
                .await
                .expect_err("a title thread");
            assert_eq!(format!("{refused:#}"), TITLE_REFUSED);
            let recapping = ThreadStartParams {
                thread_source: Some(codex_app_server_protocol::ThreadSource::Feature(
                    "system".into(),
                )),
                ..ThreadStartParams::default()
            };
            let refused = session_config(&plan, &recapping)
                .await
                .expect_err("a recap thread");
            assert_eq!(format!("{refused:#}"), RECAP_REFUSED);
            for source in [
                None,
                Some(codex_app_server_protocol::ThreadSource::User),
                Some(codex_app_server_protocol::ThreadSource::Feature(
                    "other".into(),
                )),
                Some(codex_app_server_protocol::ThreadSource::Feature(
                    "tui_side_chat".into(),
                )),
            ] {
                let session = ThreadStartParams {
                    thread_source: source.clone(),
                    ..ThreadStartParams::default()
                };
                session_config(&plan, &session)
                    .await
                    .unwrap_or_else(|e| panic!("{source:?}: {e:#}"));
            }
        });
    }

    /// A request that would move a thread atomic does not know the start of
    /// is refused, as one that would move a known thread out of where it
    /// started, or to a directory that cannot be resolved; one that leaves it
    /// where it is goes on.
    #[test]
    fn a_move_of_a_thread_is_refused() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("moves");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let unknown = hosted
                .host
                .thread_environment_refused(ThreadId::new(), None, &[])
                .expect("refused");
            assert!(
                unknown.contains("atomic does not know where this thread started"),
                "{unknown}"
            );
            let here =
                AbsolutePathBuf::from_absolute_path(std::fs::canonicalize(&home).expect("home"))
                    .expect("absolute");
            let placed = Placed {
                cwd: here.clone(),
                environments: Vec::new(),
            };
            assert_eq!(moved(&placed, Some(&here), &[]), None);
            let elsewhere = home.join("elsewhere");
            std::fs::create_dir_all(&elsewhere).expect("a directory");
            let elsewhere = AbsolutePathBuf::from_absolute_path(&elsewhere).expect("absolute");
            assert!(moved(&placed, Some(&elsewhere), &[]).is_some());
            let gone = AbsolutePathBuf::from_absolute_path(home.join("gone")).expect("absolute");
            assert!(
                moved(&placed, Some(&gone), &[]).is_some(),
                "unresolved is a move"
            );
        });
    }

    /// A fork of a thread is refused, since the server would build its
    /// configuration itself: here a fork of a running thread another client
    /// started. (A resume of a thread that ran and stopped is refused too:
    /// `app_server_socket` shows it, on an atom's finished thread.)
    #[test]
    fn a_fork_or_a_reload_is_refused() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("reload");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let started = client
                .request("thread/start", json!({ "ephemeral": true }))
                .await
                .expect("another client's thread");
            let id = started["thread"]["id"].as_str().expect("a thread id");
            let forked = client
                .request("thread/fork", json!({ "threadId": id }))
                .await
                .expect_err("a fork");
            assert!(format!("{forked:#}").contains(RELOAD_REFUSED), "{forked:#}");
        });
    }

    /// A thread another client starts on the server, configured by the
    /// server itself, has no `atomic` server, even while an atom's thread
    /// is bound to it.
    #[test]
    fn a_thread_another_client_starts_has_no_atomic_server() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-other-client");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let hosted = hosted(&home, &model).await;
            let _atom = hosted
                .atomic_tools(Arc::new(OneTool))
                .expect("an atom's binding");
            let client = Client::connect(hosted.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let started = client
                .request("thread/start", json!({ "ephemeral": true }))
                .await
                .expect("another client's thread");
            let id = started["thread"]["id"].as_str().expect("a thread id");
            let refused = client
                .request(
                    "mcpServer/tool/call",
                    json!({ "threadId": id, "server": "atomic",
                            "tool": "graph_ready", "arguments": {} }),
                )
                .await
                .expect_err("no atomic server");
            let refused = format!("{refused:#}");
            assert!(refused.contains("atomic"), "{refused}");
            assert_eq!(model.calls(), 0);
        });
    }

    /// A thread's requests to the `atomic` server carry its token, so a
    /// turn whose requests there Codex's client would send by a proxy is
    /// refused before its thread starts, and the proxy hears nothing; where
    /// the client would go direct, the turn runs, and the proxy still hears
    /// nothing. Each case runs in a process of its own, whose environment
    /// names no proxy but the case's and is no CGI request unless the case
    /// says so; each is decided as reqwest decides it: by the first of each
    /// pair of variables that holds text, and with `HTTP_PROXY` ignored for
    /// a CGI request.
    #[test]
    fn the_atomic_servers_token_never_goes_to_a_proxy() {
        use std::ffi::OsStr;
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").expect("a proxy");
        proxy
            .set_nonblocking(true)
            .expect("a listener that does not wait");
        let url = format!("http://{}", proxy.local_addr().expect("its address"));
        let url = OsStr::new(&url);
        let heard = || match proxy.accept() {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(e) => panic!("the proxy's listener: {e}"),
        };
        #[cfg(unix)]
        let not_text = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff");
        let mut refused: Vec<Vec<(&str, &OsStr)>> =
            ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
                .into_iter()
                .map(|name| vec![(name, url)])
                .collect();
        let mut runs: Vec<Vec<(&str, &OsStr)>> = vec![
            vec![("HTTP_PROXY", url), ("NO_PROXY", OsStr::new("127.0.0.1"))],
            vec![("HTTP_PROXY", url), ("REQUEST_METHOD", OsStr::new("GET"))],
        ];
        #[cfg(unix)]
        {
            // An HTTP_PROXY that is not text is passed over for http_proxy.
            refused.push(vec![("HTTP_PROXY", not_text), ("http_proxy", url)]);
            // A NO_PROXY that is not text is passed over for no_proxy.
            runs.push(vec![
                ("HTTP_PROXY", url),
                ("NO_PROXY", not_text),
                ("no_proxy", OsStr::new("127.0.0.1")),
            ]);
        }
        for env in &refused {
            crate::testing::run_test_in_own_process_with(
                "codex::app_server::tests::a_turn_a_proxy_would_carry_is_refused_alone",
                PROXY_VARIABLES,
                env,
            );
            assert!(!heard(), "with {env:?}, the proxy was sent a request");
        }
        for env in &runs {
            crate::testing::run_test_in_own_process_with(
                "codex::app_server::tests::a_turn_no_proxy_exempts_runs_alone",
                PROXY_VARIABLES,
                env,
            );
            assert!(!heard(), "with {env:?}, the proxy was sent a request");
        }
    }

    /// What a proxy test's child process is started without.
    const PROXY_VARIABLES: &[&str] = &[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ];

    #[test]
    #[ignore = "run by the_atomic_servers_token_never_goes_to_a_proxy in a child process"]
    fn a_turn_a_proxy_would_carry_is_refused_alone() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-proxied");
            let model = FakeModel::start(vec![Reply::Text("pong".into())])
                .await
                .expect("fake model");
            let refused = one_hosted_turn(
                &home,
                &model,
                &Metering::none(),
                "ping",
                Some(Arc::new(OneTool)),
            )
            .await
            .expect_err("a refusal");
            let refused = format!("{refused:#}");
            assert!(
                refused.contains(
                    "would send the thread's MCP token there through a proxy in cleartext; set \
                     NO_PROXY to include 127.0.0.1"
                ),
                "{refused}"
            );
            assert_eq!(model.calls(), 0);
        });
    }

    #[test]
    #[ignore = "run by the_atomic_servers_token_never_goes_to_a_proxy in a child process"]
    fn a_turn_no_proxy_exempts_runs_alone() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("atomic-not-proxied");
            let model = FakeModel::start(vec![Reply::Text("pong".into())])
                .await
                .expect("fake model");
            let (answer, _) = one_hosted_turn(
                &home,
                &model,
                &Metering::none(),
                "ping",
                Some(Arc::new(OneTool)),
            )
            .await
            .expect("the turn");
            assert_eq!(answer, "pong");
        });
    }

    /// The hosted server installs no logging of its own: no process-wide
    /// subscriber with its standard-error printer, log database and
    /// feedback buffer. Run in a process of its own, which has none to begin
    /// with.
    #[test]
    fn the_hosted_server_installs_no_logging_of_its_own() {
        crate::testing::run_test_in_own_process(
            "codex::app_server::tests::the_hosted_server_installs_no_logging_of_its_own_alone",
            &[],
        );
    }

    #[test]
    #[ignore = "run by the_hosted_server_installs_no_logging_of_its_own in a child process"]
    fn the_hosted_server_installs_no_logging_of_its_own_alone() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("no-logging");
            let model = FakeModel::start(vec![Reply::Text("pong".into())])
                .await
                .expect("fake model");
            let (answer, _) = one_hosted_turn(&home, &model, &Metering::none(), "ping", None)
                .await
                .expect("one turn");
            assert_eq!(answer, "pong");
        });
        // Only the first global subscriber is installed: if the server took
        // that place, this one is refused.
        assert!(
            tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default())
                .is_ok(),
            "the hosted server installed a subscriber of its own"
        );
    }

    /// Codex's memories, which read and write across a person's sessions,
    /// are off in every thread's configuration.
    #[test]
    fn codex_memories_are_off_for_atom_threads() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("memories");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let config = new_config(
                &endpoint_of(&model),
                &home,
                &home,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("config");
            assert!(!config.features.enabled(Feature::MemoryTool));
        });
    }

    /// A project's state directory and the guard of a turn run in it, as
    /// the runtime builds them: atomic's private state denied.
    #[cfg(unix)]
    fn project_state(tag: &str) -> (PathBuf, StateGuard) {
        let state = std::fs::canonicalize(scratch(tag)).expect("the state directory");
        for sub in ["codex", "private"] {
            std::fs::create_dir_all(state.join(sub)).expect("state");
        }
        let guard = StateGuard::Deny(PrivateState {
            state_dir: state.clone(),
            private: state.join("private"),
            also: Vec::new(),
        });
        (state, guard)
    }

    /// The command a test asks its model to run.
    #[cfg(unix)]
    const TOUCH: &str = "touch approved.txt";

    /// A patch, run as a command, that Codex applies as a file change.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const PATCH: &str = "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: approved.txt\n+hi\n*** End Patch\nEOF\n";

    /// A model that sends `call` and answers when it has the outcome.
    #[cfg(unix)]
    async fn caller_of(call: Reply) -> FakeModel {
        FakeModel::respond(move |request| {
            if request.to_string().contains("function_call_output") {
                Reply::Text("Done.".into())
            } else {
                call.clone()
            }
        })
        .await
        .expect("fake model")
    }

    #[cfg(unix)]
    fn command_call(arguments: Value) -> Reply {
        Reply::Tool {
            name: "exec_command".into(),
            arguments,
        }
    }

    #[cfg(unix)]
    fn command(cmd: &str) -> Reply {
        command_call(json!({"cmd": cmd, "yield_time_ms": 20000}))
    }

    /// Keep a followed turn open until the stock client's thread/resume
    /// succeeds. A fast model can otherwise finish before the client attaches.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn after_follow(state: &Path, reply: Reply) -> Reply {
        Reply::Gated {
            file: state.join("follower-ready"),
            reply: Box::new(reply),
        }
    }

    /// One attended turn of `prompt`, named `name`, on a thread of the
    /// project at `state`, run as its own task.
    #[cfg(unix)]
    fn attended_turn(
        state: &Path,
        guard: StateGuard,
        model: &FakeModel,
        name: &str,
    ) -> tokio::task::JoinHandle<anyhow::Result<(String, ThreadReport)>> {
        let (home, cwd, endpoint) = (state.join("codex"), state.join("work"), endpoint_of(model));
        std::fs::create_dir_all(&cwd).expect("the workspace");
        let spec = TurnSpec {
            prompt: "Run it.".into(),
            thread_name: Some(name.into()),
            approvals: crate::typed::Approvals::Attended,
            sandbox: crate::typed::Sandbox::WorkspaceWrite,
            ..TurnSpec::default()
        };
        tokio::spawn(async move {
            converse_async(
                &CodexPaths::without_helpers(),
                &home,
                &cwd,
                &endpoint,
                &Metering::none(),
                &guard,
                None,
                &spec,
                |_| std::future::ready(None),
            )
            .await
        })
    }

    /// A stock client following the thread named `name` of the project at
    /// `state`, attached by the project's link, and the thread's id.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    async fn follower(state: &Path, name: &str) -> (StockClient, String) {
        let link = state.join(APP_SERVER_LINK);
        crate::testing::stock::wait_for(&link).await;
        let client = StockClient::attach(&link).await;
        let id = client.follow(name).await;
        std::fs::write(state.join("follower-ready"), "").expect("release the model reply");
        (client, id)
    }

    /// Even an immediate text answer waits for the named thread's follower.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_stock_client_follows_before_the_scripted_turn_finishes() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("follow-then-finish");
            advertise_app_server(&state);
            let asked = Arc::new(tokio::sync::Notify::new());
            let requested = Arc::clone(&asked);
            let reply = after_follow(&state, Reply::Text("Done.".into()));
            let model = FakeModel::respond(move |_| {
                requested.notify_one();
                reply.clone()
            })
            .await
            .expect("fake model");
            let mut turn = attended_turn(&state, guard, &model, "check · followed");
            tokio::time::timeout(START_PATIENCE, asked.notified())
                .await
                .expect("the model was never asked");
            let follow = tokio::time::timeout(START_PATIENCE, follower(&state, "check · followed"));
            let (_client, id) = tokio::select! {
                followed = follow => followed.expect("the stock client did not follow the thread"),
                _ = &mut turn => panic!("the scripted turn finished before the client followed"),
            };
            assert!(!id.is_empty());
            let (answer, _) = tokio::time::timeout(START_PATIENCE, turn)
                .await
                .expect("the followed turn did not finish")
                .expect("turn task")
                .expect("the followed turn");
            assert_eq!(answer, "Done.");
            assert_eq!(model.calls(), 1);
        });
    }

    /// The outcome of the first tool call that reached `model`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn call_outcome(model: &FakeModel) -> String {
        model
            .requests()
            .iter()
            .map(Value::to_string)
            .find(|r| r.contains("function_call_output"))
            .expect("the call's outcome reached the model")
    }

    /// The acceptance of the project's app-server on its socket: a stock
    /// Codex client, attached by the project's own name for the socket,
    /// finds a running atom's thread, reads its transcript, and answers the
    /// approval its command waits on; the turn goes on with that answer.
    /// atomic's own client leaves the approval to it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_stock_client_reads_an_attended_atoms_thread_and_answers_its_approval() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended");
            advertise_app_server(&state);
            let model = caller_of(after_follow(&state, command(TOUCH))).await;
            let turn = attended_turn(&state, guard, &model, "check · run-1");
            let (mut client, id) = follower(&state, "check · run-1").await;
            let approval = client
                .next_approval(Duration::from_secs(60))
                .await
                .expect("no approval reached the stock client within a minute");
            assert_eq!(approval.kind, ApprovalKind::Command);
            assert_eq!(approval.params["threadId"], json!(id));
            let command = approval.params["command"]
                .as_str()
                .expect("the approval names its command");
            assert!(command.contains(TOUCH), "{}", approval.params);
            // The transcript so far, the atom's prompt, and the thread
            // waiting on the approval.
            let read = client
                .request(
                    "thread/read",
                    json!({ "threadId": id, "includeTurns": true }),
                )
                .await;
            assert!(
                read["thread"]["turns"].to_string().contains("Run it."),
                "{read}"
            );
            assert_eq!(
                read["thread"]["status"]["activeFlags"],
                json!(["waitingOnApproval"]),
                "{read}"
            );
            client
                .answer(&approval, json!({ "decision": "decline" }))
                .await;
            let (answer, _) = turn.await.expect("the turn's task").expect("the turn");
            assert_eq!(answer, "Done.");
            let outcome = call_outcome(&model);
            assert!(outcome.contains("rejected by user"), "{outcome}");
            assert!(
                !state.join("work/approved.txt").exists(),
                "a declined command ran"
            );
        });
    }

    /// A file change an attended atom's turn asks to make, even one inside
    /// its workspace, is refused before any client is asked: the model hears
    /// why, the turn goes on, and nothing is written.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attended_atoms_file_change_is_refused_before_anyone_is_asked() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended-patch");
            advertise_app_server(&state);
            let model = caller_of(after_follow(&state, command(PATCH))).await;
            let turn = attended_turn(&state, guard, &model, "check · run-3");
            let (mut client, _) = follower(&state, "check · run-3").await;
            let (answer, _) = turn.await.expect("the turn's task").expect("the turn");
            assert_eq!(answer, "Done.");
            let outcome = call_outcome(&model);
            assert!(outcome.contains(NO_FILE_CHANGES), "{outcome}");
            assert!(
                client.next_approval(Duration::ZERO).await.is_none(),
                "a client was asked"
            );
            assert!(
                !state.join("work/approved.txt").exists(),
                "a refused change was made"
            );
        });
    }

    /// A command whose call asks to leave the sandbox, or for more than it,
    /// is refused by atomic before any client is asked: the model hears
    /// why, and the stock client following the thread is never asked.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_call_past_the_sandbox_is_refused_before_anyone_is_asked() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended-escalation");
            advertise_app_server(&state);
            let model = caller_of(after_follow(
                &state,
                command_call(json!({
                    "cmd": TOUCH,
                    "yield_time_ms": 20000,
                    "sandbox_permissions": "require_escalated",
                    "justification": "Allow it?",
                })),
            ))
            .await;
            let turn = attended_turn(&state, guard, &model, "check · run-4");
            let (mut client, _) = follower(&state, "check · run-4").await;
            let (answer, _) = turn.await.expect("the turn's task").expect("the turn");
            assert_eq!(answer, "Done.");
            let outcome = call_outcome(&model);
            assert!(outcome.contains(PAST_THE_SANDBOX), "{outcome}");
            assert!(
                client.next_approval(Duration::ZERO).await.is_none(),
                "a client was asked"
            );
            assert!(!state.join("work/approved.txt").exists(), "the command ran");
        });
    }

    /// Only an approval of this one command, a refusal or a cancellation is
    /// taken from a client for an atom's thread: an approval for the rest
    /// of the session, a rule to keep or a network rule is refused, and no
    /// rule is written.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_client_may_approve_an_atoms_command_once_only() {
        use codex_app_server_protocol::{
            CommandExecutionApprovalDecision as Decision, ExecPolicyAmendment,
            NetworkPolicyAmendment, NetworkPolicyRuleAction,
        };
        crate::testing::on_codex_runtime(async {
            for (n, decision) in [
                Decision::AcceptForSession,
                Decision::AcceptWithExecpolicyAmendment {
                    execpolicy_amendment: ExecPolicyAmendment {
                        command: vec!["touch".into()],
                    },
                },
                Decision::ApplyNetworkPolicyAmendment {
                    network_policy_amendment: NetworkPolicyAmendment {
                        host: "example.com".into(),
                        action: NetworkPolicyRuleAction::Allow,
                    },
                },
            ]
            .into_iter()
            .enumerate()
            {
                let (state, guard) = project_state(&format!("attended-once-{n}"));
                advertise_app_server(&state);
                let model = caller_of(after_follow(&state, command(TOUCH))).await;
                let name = format!("check · once-{n}");
                let turn = attended_turn(&state, guard, &model, &name);
                let (mut client, _) = follower(&state, &name).await;
                let approval = client
                    .next_approval(Duration::from_secs(60))
                    .await
                    .expect("no approval reached the stock client within a minute");
                let decision = serde_json::to_value(decision).expect("a decision");
                client
                    .answer(&approval, json!({ "decision": decision }))
                    .await;
                let (answer, _) = turn.await.expect("the turn's task").expect("the turn");
                assert_eq!(answer, "Done.");
                let outcome = call_outcome(&model);
                assert!(outcome.contains(ONLY_THIS_ONCE), "{decision}: {outcome}");
                assert!(
                    !state.join("work/approved.txt").exists(),
                    "{decision}: it ran"
                );
                let rules = state.join("codex/rules");
                assert!(
                    rules.symlink_metadata().is_err(),
                    "{decision}: a rule was kept"
                );
            }
        });
    }

    /// An approval of an atom's thread is put to a person only when the
    /// thread is attended and atomic saw the model's call, asking for
    /// nothing past the sandbox; every other approval is refused.
    #[test]
    fn only_an_attended_call_within_the_sandbox_is_put_to_a_person() {
        use codex_protocol::approvals::ApplyPatchApprovalRequestEvent;
        use codex_protocol::protocol::ExecApprovalRequestEvent;
        let command = |extra: Value| -> ExecApprovalRequestEvent {
            let mut event = json!({
                "call_id": "seen", "started_at_ms": 0, "command": ["touch", "a"],
                "cwd": "/w", "parsed_cmd": [],
            });
            for (k, v) in extra.as_object().expect("fields") {
                event[k] = v.clone();
            }
            serde_json::from_value(event).expect("an approval request")
        };
        let change = |extra: Value| -> ApplyPatchApprovalRequestEvent {
            let mut event = json!({"call_id": "seen", "started_at_ms": 0, "changes": {}});
            for (k, v) in extra.as_object().expect("fields") {
                event[k] = v.clone();
            }
            serde_json::from_value(event).expect("an approval request")
        };
        let hooks = |attended: bool, calls: &[(&str, bool)]| ThreadHooks {
            events: Some(mpsc::unbounded_channel().0),
            attended,
            calls: calls.iter().map(|(c, p)| ((*c).to_owned(), *p)).collect(),
            roots: vec![PathBuf::from("/")],
        };
        fn asked(hooks: &ThreadHooks, approval: ThreadApproval<'_>) -> bool {
            atom_decision(hooks, approval).is_none()
        }
        fn within(hooks: &ThreadHooks, approval: ThreadApproval<'_>) -> bool {
            within_the_sandbox(hooks, approval).is_none()
        }
        let attended = hooks(true, &[("seen", false)]);
        let plain = command(json!({}));
        assert!(asked(&attended, ThreadApproval::Command(&plain)));
        // Every file change is refused first, however plain, while a patch
        // is applied outside the sandbox; the second layer, below, would put
        // a plain one to a person.
        let plain_change = change(json!({}));
        assert_eq!(
            atom_decision(&attended, ThreadApproval::FileChange(&plain_change)),
            Some(ReviewDecision::denied(NO_FILE_CHANGES))
        );
        assert!(within(&attended, ThreadApproval::FileChange(&plain_change)));
        // Unattended, or a call atomic never saw, or one past the sandbox.
        assert!(!asked(
            &hooks(false, &[("seen", false)]),
            ThreadApproval::Command(&plain)
        ));
        assert!(!asked(&hooks(true, &[]), ThreadApproval::Command(&plain)));
        assert!(!asked(
            &hooks(true, &[("seen", true)]),
            ThreadApproval::Command(&plain)
        ));
        for extra in [
            json!({"kind": "write_stdin"}),
            json!({"kind": "human_command"}),
            json!({"network_approval_context": {"host": "example.com", "protocol": "https"}}),
            json!({"additional_permissions": {"network": {"enabled": true}}}),
        ] {
            let event = command(extra.clone());
            assert!(
                !asked(&attended, ThreadApproval::Command(&event)),
                "{extra}"
            );
        }
        let rooted = change(json!({"grant_root": "/"}));
        assert!(!within(&attended, ThreadApproval::FileChange(&rooted)));
    }

    /// A call id the model uses twice is past the sandbox, whichever of
    /// its calls asked for what, and a call marked past stays past; calls
    /// under distinct ids are each their own.
    #[test]
    fn a_call_id_seen_twice_is_past_the_sandbox() {
        for (first, second) in [(true, false), (false, true), (false, false)] {
            let mut calls = HashMap::new();
            record_call(&mut calls, "x".into(), first);
            record_call(&mut calls, "x".into(), second);
            assert_eq!(calls.get("x"), Some(&true), "{first} then {second}");
        }
        let mut calls = HashMap::new();
        record_call(&mut calls, "a".into(), false);
        record_call(&mut calls, "b".into(), true);
        assert_eq!(calls.get("a"), Some(&false));
        assert_eq!(calls.get("b"), Some(&true));
    }

    /// A file change is within the thread's writable directories only when
    /// every path it touches, a moved file's destination included, resolves
    /// inside one: not through `..`, a link out, a relative path, or a
    /// directory atomic may not search.
    #[cfg(unix)]
    #[test]
    fn a_file_change_outside_the_writable_directories_is_outside() {
        use codex_protocol::protocol::FileChange;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::fs::canonicalize(scratch("change-roots")).expect("scratch");
        let (root, elsewhere) = (dir.join("root"), dir.join("elsewhere"));
        for d in [&root, &elsewhere] {
            std::fs::create_dir_all(d).expect("dir");
        }
        std::os::unix::fs::symlink(&elsewhere, root.join("out")).expect("a link out");
        let locked = root.join("locked");
        std::fs::create_dir_all(locked.join("inner")).expect("dir");
        let roots = vec![root.clone()];
        let add = || FileChange::Add {
            content: String::new(),
        };
        let one = |path: PathBuf, change: FileChange| HashMap::from([(path, change)]);
        assert!(!changes_outside(&one(root.join("a/b.txt"), add()), &roots));
        assert!(!changes_outside(
            &one(
                root.join("c.txt"),
                FileChange::Update {
                    unified_diff: String::new(),
                    move_path: Some(root.join("d.txt")),
                },
            ),
            &roots
        ));
        for outside in [
            dir.join("x.txt"),
            root.join("../x.txt"),
            root.join("new/../../x.txt"),
            root.join("out/x.txt"),
            PathBuf::from("relative.txt"),
        ] {
            assert!(
                changes_outside(&one(outside.clone(), add()), &roots),
                "{}",
                outside.display()
            );
        }
        assert!(changes_outside(
            &one(
                root.join("c.txt"),
                FileChange::Update {
                    unified_diff: String::new(),
                    move_path: Some(elsewhere.join("d.txt")),
                },
            ),
            &roots
        ));
        // Behind a directory atomic may not search: permission denied, not
        // "not there", so outside.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock");
        let behind = changes_outside(&one(locked.join("inner/x.txt"), add()), &roots);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).expect("unlock");
        assert!(
            behind,
            "a path behind an unsearchable directory was taken as inside"
        );
        // With no writable directory, nothing is inside.
        assert!(changes_outside(&one(root.join("a.txt"), add()), &[]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two calls under one call id in one response are both refused before
    /// anyone is asked, whichever asks past the sandbox, in either order;
    /// under distinct ids only the one past it is.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn calls_sharing_an_id_are_refused_before_anyone_is_asked() {
        crate::testing::on_codex_runtime(async {
            let escalated = json!({
                "cmd": TOUCH, "yield_time_ms": 20000,
                "sandbox_permissions": "require_escalated", "justification": "Allow it?",
            });
            let plain = json!({"cmd": TOUCH, "yield_time_ms": 20000});
            for (n, ids, asked) in [
                (0, [("x", &escalated), ("x", &plain)], 0),
                (1, [("x", &plain), ("x", &escalated)], 0),
                (2, [("a", &plain), ("b", &escalated)], 1),
            ] {
                let calls: Vec<(String, String, Value)> = ids
                    .iter()
                    .map(|(id, args)| {
                        ((*id).to_owned(), "exec_command".to_owned(), (*args).clone())
                    })
                    .collect();
                let (state, guard) = project_state(&format!("attended-ids-{n}"));
                let model = caller_of(after_follow(&state, Reply::Calls(calls))).await;
                advertise_app_server(&state);
                let name = format!("check · ids-{n}");
                let turn = attended_turn(&state, guard, &model, &name);
                let (mut client, _) = follower(&state, &name).await;
                let mut turn = turn;
                let mut approvals = 0;
                let ended = loop {
                    tokio::select! {
                        approval = client.next_approval(Duration::from_secs(60)) => {
                            let approval = approval.expect("the turn neither asked nor ended");
                            approvals += 1;
                            client.answer(&approval, json!({ "decision": "decline" })).await;
                        }
                        ended = &mut turn => break ended,
                    }
                };
                let (answer, _) = ended.expect("the turn's task").expect("the turn");
                assert_eq!(answer, "Done.", "case {n}");
                let outcome = model
                    .requests()
                    .iter()
                    .map(Value::to_string)
                    .find(|r| r.contains("function_call_output"))
                    .expect("the calls' outcomes reached the model");
                assert!(outcome.contains(PAST_THE_SANDBOX), "case {n}: {outcome}");
                assert!(
                    !state.join("work/approved.txt").exists(),
                    "case {n}: a command ran"
                );
                assert_eq!(approvals, asked, "case {n}");
            }
        });
    }

    /// A call's arguments ask past the sandbox unless they are plain: any
    /// sandbox override but `use_default`, extra permissions, a rule, or
    /// arguments atomic cannot read.
    #[test]
    fn a_calls_arguments_ask_past_the_sandbox_unless_they_are_plain() {
        for plain in [
            r#"{"cmd":"ls"}"#,
            r#"{"cmd":"ls","sandbox_permissions":"use_default"}"#,
        ] {
            assert!(!asks_past_the_sandbox(plain), "{plain}");
        }
        for past in [
            r#"{"cmd":"ls","sandbox_permissions":"require_escalated"}"#,
            r#"{"cmd":"ls","sandbox_permissions":"with_additional_permissions"}"#,
            r#"{"cmd":"ls","sandbox_permissions":null}"#,
            r#"{"cmd":"ls","additional_permissions":{}}"#,
            r#"{"cmd":"ls","prefix_rule":["ls"]}"#,
            r#"{"cmd":"ls","with_escalated_permissions":true}"#,
            r#"["ls"]"#,
            "not json",
        ] {
            assert!(asks_past_the_sandbox(past), "{past}");
        }
    }

    /// A tool call whose arguments atomic cannot read, because the model's
    /// provider sent them encrypted, asks past the sandbox; a free-form call
    /// does not; an item that calls no tool is none.
    #[test]
    fn encrypted_arguments_ask_past_the_sandbox() {
        let call = |extra: Value| -> ResponseItem {
            let mut item = json!({
                "type": "function_call", "name": "exec_command",
                "arguments": "{\"cmd\":\"ls\"}", "call_id": "c",
            });
            for (k, v) in extra.as_object().expect("fields") {
                item[k] = v.clone();
            }
            serde_json::from_value(item).expect("a function call")
        };
        assert_eq!(tool_call(&call(json!({}))), Some(("c".to_owned(), false)));
        assert_eq!(
            tool_call(&call(json!({"encrypted_function_args": ["x"]}))),
            Some(("c".to_owned(), true))
        );
        let custom: ResponseItem = serde_json::from_value(json!({
            "type": "custom_tool_call", "call_id": "p", "name": "apply_patch", "input": "x",
        }))
        .expect("a custom call");
        assert_eq!(tool_call(&custom), Some(("p".to_owned(), false)));
        let message: ResponseItem = serde_json::from_value(json!({
            "type": "message", "role": "assistant", "content": [],
        }))
        .expect("a message");
        assert_eq!(tool_call(&message), None);
    }

    /// An attended turn waits for an answer no longer than atomic's bound
    /// when its atom sets no time limit: with nobody attached, it ends, and
    /// says why.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attended_turn_nobody_answers_ends_at_atomics_bound() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended-unanswered");
            advertise_app_server(&state);
            let model = caller_of(command(TOUCH)).await;
            let turn = attended_turn(&state, guard, &model, "check · run-5");
            let ended = tokio::time::timeout(ATTENDED_PATIENCE * 12, turn)
                .await
                .expect("the attended turn waited past atomic's bound")
                .expect("the turn's task");
            let Err(e) = ended else {
                panic!("an unanswered turn answered");
            };
            assert!(format!("{e:#}").contains(ATTENDED_TIMED_OUT), "{e:#}");
        });
    }

    /// An attended turn runs only on the server the project's link names,
    /// where a person's client finds it; elsewhere it is refused before the
    /// model is called.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attended_turn_on_a_server_the_link_does_not_name_is_refused() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended-unlinked");
            let model = caller_of(command(TOUCH)).await;
            let refused = attended_turn(&state, guard, &model, "check · run-6")
                .await
                .expect("the turn's task")
                .expect_err("an attended turn no client can find");
            assert_eq!(refused.to_string(), ATTENDED_UNLINKED);
            assert_eq!(model.calls(), 0);
        });
    }

    /// Elsewhere than Linux and macOS an attended turn is refused before
    /// the model is called, saying why: there an atom's command could reach
    /// the app-server's socket and answer the approval itself. The attended
    /// tests above run on Linux and macOS; this one shows the refusal where
    /// they do not.
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    #[test]
    fn an_attended_turn_elsewhere_is_refused_before_the_model_is_called() {
        crate::testing::on_codex_runtime(async {
            let (state, guard) = project_state("attended-platform");
            let model = caller_of(command(TOUCH)).await;
            let refused = attended_turn(&state, guard, &model, "check · run-7")
                .await
                .expect("the turn's task")
                .expect_err("an attended turn elsewhere");
            assert_eq!(refused.to_string(), ATTENDED_PLATFORM);
            assert_eq!(model.calls(), 0);
        });
    }

    /// Only an answer to `initialize` with a user agent and a Codex home is
    /// taken for Codex's app-server's.
    #[test]
    fn only_an_app_servers_greeting_is_taken_for_one() {
        assert!(is_app_server_greeting(
            &json!({"userAgent": "codex/0.169", "codexHome": "/h", "platformOs": "linux"})
        ));
        for other in [
            json!({}),
            json!(null),
            json!({"userAgent": "codex/0.169"}),
            json!({"userAgent": "", "codexHome": "/h"}),
            json!({"userAgent": 1, "codexHome": "/h"}),
            json!({"serverInfo": {"name": "something else"}}),
        ] {
            assert!(!is_app_server_greeting(&other), "{other}");
        }
    }

    /// Attended atoms run on Linux and macOS only, where no atom's command
    /// can reach the app-server's socket.
    #[test]
    fn attended_atoms_run_on_linux_and_macos_only() {
        assert!(attended_runs_on("linux"));
        assert!(attended_runs_on("macos"));
        for os in ["windows", "freebsd", "ios", "Linux", "macOS", ""] {
            assert!(!attended_runs_on(os), "{os}");
        }
    }

    /// A stock client attached to a server whose threads use an endpoint of
    /// atomic's own is told no OpenAI sign-in is needed, so Codex's terminal
    /// client shows the thread rather than a sign-in screen.
    #[cfg(unix)]
    #[test]
    fn a_stock_client_of_an_endpoint_server_is_not_asked_to_sign_in() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("account");
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let server = hosted(&home, &model).await;
            let client = StockClient::attach(server.socket()).await;
            let account = client
                .request("account/read", json!({ "refreshToken": false }))
                .await;
            assert_eq!(account["requiresOpenaiAuth"], json!(false), "{account}");
        });
    }

    /// An attended turn whose sandbox denies nothing is refused before the
    /// model is called: Codex would offer its refused commands a run
    /// outside the sandbox.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_attended_turn_whose_sandbox_denies_nothing_is_refused() {
        crate::testing::on_codex_runtime(async {
            let home = scratch("attended-unconfined");
            let model = FakeModel::start(vec![Reply::Text("Done.".into())])
                .await
                .expect("fake model");
            let refused = converse_async(
                &CodexPaths::without_helpers(),
                &home,
                &home,
                &endpoint_of(&model),
                &Metering::none(),
                &StateGuard::NoProjectState,
                None,
                &TurnSpec {
                    prompt: "Run it.".into(),
                    approvals: crate::typed::Approvals::Attended,
                    ..TurnSpec::default()
                },
                |_| std::future::ready(None),
            )
            .await
            .expect_err("an attended turn with nothing denied");
            assert_eq!(refused.to_string(), ATTENDED_UNCONFINED);
            assert_eq!(model.calls(), 0);
        });
    }

    /// Only the process that keeps the project's app-server link names its
    /// server there: another process's server, such as an evaluation's
    /// beside a running serve, keeps only its own name.
    #[cfg(unix)]
    #[test]
    fn only_the_process_that_keeps_the_link_names_its_server_by_it() {
        crate::testing::on_codex_runtime(async {
            let model = FakeModel::start(Vec::new()).await.expect("fake model");
            let unkept = scratch("link-unkept");
            drop(hosted(&unkept, &model).await);
            assert!(
                unkept.join(APP_SERVER_LINK).symlink_metadata().is_err(),
                "a server named itself by the project's link"
            );
            let kept = scratch("link-kept");
            advertise_app_server(&kept);
            let server = hosted(&kept, &model).await;
            let link = kept.join(APP_SERVER_LINK);
            assert_eq!(
                std::fs::read_link(&link).expect("the project's link"),
                server.socket()
            );
            assert!(server.named_by_link(&kept));
            app_server_answers(&link, Duration::from_secs(30))
                .await
                .expect("the server answers by the project's link");
        });
    }

    /// Where the fork tests keep a server's threads.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Store {
        /// In memory, as the hosted server keeps them.
        Memory,
        /// In Codex's local store, on disk in the server's home.
        Disk,
    }

    /// The developer instructions of the thread the fork tests fork.
    const DEVELOPER_MARK: &str = "fork-probe developer instructions.";

    /// How long a fork test waits for a turn, or for its model call.
    const TURN_PATIENCE: Duration = Duration::from_secs(60);

    /// The turns of the fork tests, by name.
    const FORK_TURNS: &[&str] = &["one", "two", "stalled", "retry-one", "retry-two"];

    fn prompt_of(turn: &str) -> String {
        format!("fork-probe prompt {turn}.")
    }

    fn answer_of(turn: &str) -> String {
        format!("fork-probe answer {turn}.")
    }

    /// What the fork tests' model answers a call: the answer of the turn
    /// whose prompt comes last in it, and, for the stalled turn, nothing
    /// until `gate` exists, which no test makes.
    fn fork_model_reply(request: &Value, gate: &Path) -> Reply {
        let sent = request.to_string();
        let last = FORK_TURNS
            .iter()
            .filter_map(|turn| sent.rfind(&prompt_of(turn)).map(|at| (at, *turn)))
            .max();
        match last {
            Some((_, "stalled")) => Reply::Gated {
                file: gate.to_owned(),
                reply: Box::new(Reply::Text(answer_of("stalled"))),
            },
            Some((_, turn)) => Reply::Text(answer_of(turn)),
            None => Reply::Text("fork-probe answer to no prompt.".into()),
        }
    }

    /// Run `turn` on an atom's thread to its end, as atomic runs a turn, and
    /// return its id as `turn/start` answered it.
    async fn run_source_turn(thread: &mut HostedThread, turn: &str) -> String {
        thread
            .await_idle(TURN_PATIENCE)
            .await
            .expect("the thread is idle");
        let id = thread
            .start_turn(&TurnSpec {
                prompt: prompt_of(turn),
                ..TurnSpec::default()
            })
            .await
            .expect("turn/start");
        let mut errors = Vec::new();
        loop {
            let event = tokio::time::timeout(TURN_PATIENCE, thread.next_event())
                .await
                .unwrap_or_else(|_| panic!("turn {turn} did not end: {errors:?}"))
                .expect("the thread's next event");
            match event.msg {
                EventMsg::TurnComplete(done) => {
                    assert_eq!(done.turn_id, id, "turn {turn}'s id where it ends");
                    assert_eq!(
                        done.last_agent_message,
                        Some(answer_of(turn)),
                        "turn {turn}'s answer: {errors:?}"
                    );
                    return id;
                }
                EventMsg::TurnAborted(_) => panic!("turn {turn} was aborted: {errors:?}"),
                EventMsg::Error(error) => errors.push(error.message),
                _ => {}
            }
        }
    }

    /// Run `turn` on `thread`, a thread atomic did not start (a fork), on
    /// `server` through `client`, to its end: its id and its answer.
    async fn run_turn_on(
        server: &Arc<Hosted>,
        client: &Client,
        thread: &str,
        turn: &str,
    ) -> (String, Option<String>) {
        let thread_id = ThreadId::from_string(thread).expect("the thread's id");
        let (events, mut received) = mpsc::unbounded_channel();
        server.host.threads.lock().expect("hosted threads").insert(
            thread_id,
            ThreadHooks {
                events: Some(events),
                attended: false,
                calls: HashMap::new(),
                roots: Vec::new(),
            },
        );
        let started = client
            .request(
                "turn/start",
                json!({
                    "threadId": thread,
                    "input": [{ "type": "text", "text": prompt_of(turn) }],
                }),
            )
            .await
            .expect("turn/start on the fork");
        let id = started["turn"]["id"]
            .as_str()
            .expect("the turn's id")
            .to_owned();
        let mut errors = Vec::new();
        let answer = loop {
            let event: Event = tokio::time::timeout(TURN_PATIENCE, received.recv())
                .await
                .unwrap_or_else(|_| panic!("turn {turn} did not end: {errors:?}"))
                .expect("the fork's events");
            match event.msg {
                EventMsg::TurnComplete(done) => {
                    assert_eq!(done.turn_id, id, "turn {turn}'s id where it ends");
                    break done.last_agent_message;
                }
                EventMsg::TurnAborted(_) => panic!("turn {turn} was aborted: {errors:?}"),
                EventMsg::Error(error) => errors.push(error.message),
                _ => {}
            }
        };
        server
            .host
            .threads
            .lock()
            .expect("hosted threads")
            .remove(&thread_id);
        (id, answer)
    }

    fn fork_params(source: &str, last_turn_id: &str, cwd: Option<&Path>) -> Value {
        let mut params =
            json!({ "threadId": source, "lastTurnId": last_turn_id, "model": "synthetic" });
        if let Some(cwd) = cwd {
            params["cwd"] = json!(cwd);
        }
        params
    }

    /// Fork through `last_turn_id` using the fixture's single-use exception.
    async fn fork_at(
        server: &Arc<Hosted>,
        client: &Client,
        source: &str,
        last_turn_id: &str,
        cwd: Option<&Path>,
    ) -> anyhow::Result<String> {
        let source_id = ThreadId::from_string(source).context("the source's id")?;
        server
            .host
            .forkable
            .lock()
            .expect("forkable threads")
            .insert(source_id);
        let forked = client
            .request("thread/fork", fork_params(source, last_turn_id, cwd))
            .await;
        // A malformed request or lost connection can fail before the host sees it.
        server
            .host
            .forkable
            .lock()
            .expect("forkable threads")
            .remove(&source_id);
        let forked = forked?;
        if let Some(cwd) = cwd {
            assert_eq!(
                forked["cwd"],
                json!(cwd),
                "the fork uses the restored worktree"
            );
        }
        let id = forked["thread"]["id"]
            .as_str()
            .context("thread/fork answered with no thread id")?;
        let fork_id = ThreadId::from_string(id).context("the fork's id")?;
        assert_ne!(fork_id, source_id, "a fork receives its own thread id");
        assert_eq!(
            forked["thread"]["forkedFromId"].as_str(),
            Some(source),
            "a fork records its source thread"
        );
        Ok(id.to_owned())
    }

    /// The ids of the turns `thread/read` gives for `thread`, and its whole
    /// reply as text.
    async fn turns_of(client: &Client, thread: &str) -> (Vec<String>, String) {
        let read = client
            .request(
                "thread/read",
                json!({ "threadId": thread, "includeTurns": true }),
            )
            .await
            .expect("thread/read");
        let ids = read["thread"]["turns"]
            .as_array()
            .expect("thread/read returned turns")
            .iter()
            .map(|turn| turn["id"].as_str().expect("a turn's id").to_owned())
            .collect();
        (ids, read.to_string())
    }

    /// The first model call, from call `from` on, that carries `turn`'s
    /// prompt.
    fn call_of(model: &FakeModel, from: usize, turn: &str) -> Option<Value> {
        model
            .requests()
            .into_iter()
            .skip(from)
            .find(|call| call.to_string().contains(&prompt_of(turn)))
    }

    /// Check the fixture transcript carried by the model call. The public fork's
    /// policy remains server-built, and these assertions cover its history.
    fn assert_fork_transcript(call: &Value, completed: &[&str], retry: &str) {
        assert!(call["input"].is_array(), "model call input");
        let transcript = call["input"].to_string();
        let expected: Vec<_> = completed
            .iter()
            .flat_map(|turn| [prompt_of(turn), answer_of(turn)])
            .chain(std::iter::once(prompt_of(retry)))
            .collect();
        for turn in FORK_TURNS {
            for marker in [prompt_of(turn), answer_of(turn)] {
                assert_eq!(
                    transcript.matches(&marker).count(),
                    usize::from(expected.contains(&marker)),
                    "occurrences of {marker:?} in model input"
                );
            }
        }
        let positions: Vec<_> = expected
            .iter()
            .map(|marker| transcript.find(marker).expect("the recorded turn marker"))
            .collect();
        assert!(
            positions.windows(2).all(|items| items[0] < items[1]),
            "model sees the recorded history in order"
        );
        assert_eq!(
            transcript.matches(DEVELOPER_MARK).count(),
            1,
            "recorded developer instructions are inherited once"
        );
        assert!(!transcript.contains("turn_aborted"));
    }

    /// Stop the hosted runtime with the turn still in flight.
    async fn lose(server: &Hosted) {
        assert!(server.stop(TURN_PATIENCE).await, "the server stopped");
    }

    /// Two turns of an atom's thread run, each id kept; the thread is forked
    /// at the first, as a turn to be run again would be, and a turn on the
    /// fork runs; then a turn is left midway and the thread is forked at the
    /// last turn that completed. Each fork, and the model call of its turn,
    /// carries the turns before the fork and nothing after.
    async fn fork_at_a_recorded_turn(store: Store) {
        let home = scratch(match store {
            Store::Memory => "fork-memory",
            Store::Disk => "fork-disk",
        });
        if store == Store::Disk {
            ON_DISK
                .lock()
                .expect("homes kept on disk")
                .push(home.clone());
        }
        let gate = home.join("never");
        let reply = move |request: &Value| fork_model_reply(request, &gate);
        let model = FakeModel::respond(reply).await.expect("fake model");
        let server = hosted(&home, &model).await;
        let endpoint = endpoint_of(&model);
        let mut config = new_config(&endpoint, &home, &home, CodexPaths::without_helpers().0)
            .await
            .expect("a thread's configuration");
        // As `converse_async` keeps an atom's thread.
        config.developer_instructions = Some(DEVELOPER_MARK.to_owned());
        config.ephemeral = false;
        config.thread_unload_delay = Duration::ZERO;
        let mut source = server
            .start_thread(config, None, None, false, &[])
            .await
            .expect("an atom's thread");
        let source_id = source.id.clone();
        // Two turns, each id kept as `turn/start` answers it.
        let one = run_source_turn(&mut source, "one").await;
        let two = run_source_turn(&mut source, "two").await;
        eprintln!("fork-probe: {store:?}: thread {source_id}, turn one {one}, turn two {two}");
        assert_ne!(one, two, "each turn has an id of its own");
        assert_eq!(model.calls(), 2, "one model call per completed turn");

        // A fork at turn one, and a turn on it.
        let client = Client::connect(server.socket(), Answers::Refuse)
            .await
            .expect("a client");
        let calls = model.calls();
        let fork = fork_at(&server, &client, &source_id, &one, None)
            .await
            .expect("a fork at turn one");
        let (retry, answer) = run_turn_on(&server, &client, &fork, "retry-one").await;
        assert_eq!(answer, Some(answer_of("retry-one")));
        assert_eq!(model.calls() - calls, 1, "one model call on the fork");
        let call = call_of(&model, calls, "retry-one").expect("model call on the first fork");
        assert_fork_transcript(&call, &["one"], "retry-one");
        let (turns, read) = turns_of(&client, &fork).await;
        assert_eq!(
            turns,
            [one.clone(), retry],
            "the first fork retains only turn one and its retry"
        );
        assert!(read.contains(&prompt_of("one")) && read.contains(&answer_of("one")));
        assert!(!read.contains(&prompt_of("two")) && !read.contains(&answer_of("two")));

        // A turn left midway: its model call never answers.
        let calls = model.calls();
        source
            .await_idle(TURN_PATIENCE)
            .await
            .expect("the thread is idle");
        let stalled = source
            .start_turn(&TurnSpec {
                prompt: prompt_of("stalled"),
                ..TurnSpec::default()
            })
            .await
            .expect("turn/start");
        let until = std::time::Instant::now() + TURN_PATIENCE;
        while call_of(&model, calls, "stalled").is_none() {
            assert!(
                std::time::Instant::now() < until,
                "the stalled turn calls the model"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        eprintln!("fork-probe: {store:?}: turn {stalled} waits on the model");
        let resumed = match store {
            // Interrupted, its server still running.
            Store::Memory => {
                source.interrupt().await.expect("interrupt the turn");
                loop {
                    let event = tokio::time::timeout(TURN_PATIENCE, source.next_event())
                        .await
                        .expect("the stalled turn stops")
                        .expect("the thread's next event");
                    match event.msg {
                        EventMsg::TurnAborted(aborted) => {
                            eprintln!("fork-probe: {store:?}: {:?} aborted", aborted.turn_id);
                            break;
                        }
                        EventMsg::TurnComplete(_) => panic!("the stalled turn completed"),
                        _ => {}
                    }
                }
                Arc::clone(&server)
            }
            // Its server lost with the model call in flight, and a server
            // started afresh on the same home.
            Store::Disk => {
                source
                    .thread
                    .flush_rollout()
                    .await
                    .expect("persist the in-progress fork boundary");
                lose(&server).await;
                hosted(&home, &model).await
            }
        };
        let client = Client::connect(resumed.socket(), Answers::Refuse)
            .await
            .expect("a client");
        if store == Store::Disk {
            let refused = fork_at(&resumed, &client, &source_id, &stalled, None)
                .await
                .expect_err("an in-progress turn cannot be a fork boundary");
            let expected = format!("lastTurnId '{stalled}' identifies an in-progress turn");
            assert!(format!("{refused:#}").contains(&expected), "{refused:#}");
        }
        let calls = model.calls();
        let fork = fork_at(&resumed, &client, &source_id, &two, None)
            .await
            .expect("a fork at turn two");
        let (retry, answer) = run_turn_on(&resumed, &client, &fork, "retry-two").await;
        assert_eq!(answer, Some(answer_of("retry-two")));
        assert_eq!(
            model.calls() - calls,
            1,
            "one model call on the second fork"
        );
        let call = call_of(&model, calls, "retry-two").expect("model call on the second fork");
        assert_fork_transcript(&call, &["one", "two"], "retry-two");
        let (turns, read) = turns_of(&client, &fork).await;
        assert_eq!(
            turns,
            [one, two.clone(), retry],
            "the second fork retains both completed turns"
        );
        assert!(read.contains(&prompt_of("two")) && read.contains(&answer_of("two")));
        assert!(!read.contains(&prompt_of("stalled")) && !read.contains(&answer_of("stalled")));

        // Kept in memory, a thread is gone with its server: a server started
        // afresh has nothing to fork.
        if store == Store::Memory {
            lose(&resumed).await;
            let fresh = hosted(&home, &model).await;
            let client = Client::connect(fresh.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let lost = fork_at(&fresh, &client, &source_id, &two, None)
                .await
                .expect_err("an in-memory thread is gone with its server");
            let expected = format!("no rollout found for thread id {source_id}");
            assert!(format!("{lost:#}").contains(&expected), "{lost:#}");
        }
    }

    #[cfg(unix)]
    struct ForkHolder(std::process::Child);

    #[cfg(unix)]
    impl Drop for ForkHolder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    fn fork_worktrees(root: &Path) -> crate::worktree::Worktrees {
        let repo = crate::git::Git::find()
            .expect("git")
            .repo(root.join("source.git"));
        crate::worktree::Worktrees::new(repo, root.join("worktrees"))
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "started by the process-loss fork test"]
    fn recorded_turn_fork_holder() {
        crate::testing::on_codex_runtime(async {
            let root =
                PathBuf::from(std::env::var_os("ATOMIC_TEST_FORK_ROOT").expect("fixture root"));
            let base = std::env::var("ATOMIC_TEST_FORK_BASE").expect("fixture base");
            let endpoint = ModelEndpoint {
                base_url: std::env::var("ATOMIC_TEST_FORK_MODEL").expect("local model endpoint"),
                model: "synthetic".into(),
                api_key_env: None,
                sign_in: None,
            };
            let home = root.join("codex");
            // Codex creates its control-lock directory under an existing home.
            codex_uds::prepare_private_socket_directory(&home)
                .await
                .expect("create the holder's private Codex home");
            ON_DISK
                .lock()
                .expect("homes kept on disk")
                .push(home.clone());
            let worktrees = fork_worktrees(&root);
            let tree = worktrees
                .prepare("fork", "turn", &base)
                .expect("initial worktree");

            let server = hosted_at(&home, &endpoint).await;
            let mut config = new_config(
                &endpoint,
                &home,
                &tree.path,
                CodexPaths::without_helpers().0,
            )
            .await
            .expect("a thread's configuration");
            config.developer_instructions = Some(DEVELOPER_MARK.to_owned());
            config.ephemeral = false;
            config.thread_unload_delay = Duration::ZERO;
            let mut source = server
                .start_thread(config, None, None, false, &[])
                .await
                .expect("an atom's thread");
            let turn = run_source_turn(&mut source, "one").await;
            source
                .thread
                .flush_rollout()
                .await
                .expect("flush completed turn");
            let read = source
                .request(
                    "thread/read",
                    json!({ "threadId": &source.id, "includeTurns": true }),
                )
                .await
                .expect("read the completed turn's input identity");
            let [completed] = read["thread"]["turns"]
                .as_array()
                .expect("source turns")
                .as_slice()
            else {
                panic!("expected one completed source turn");
            };
            assert_eq!(completed["id"], turn);
            let mut inputs = completed["items"]
                .as_array()
                .expect("source turn items")
                .iter()
                .filter(|item| item["type"] == "userMessage");
            let input_id = inputs.next().expect("a source user message")["clientId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .expect("the source's exact client input ID");
            assert!(inputs.next().is_none());
            std::fs::write(tree.path.join("tracked.txt"), "completed edit\n")
                .expect("write the completed edit");
            let commit = worktrees
                .commit(&tree, "Recorded turn", &crate::git::Signature::default())
                .expect("completed turn commit");
            let checkpoint = serde_json::to_vec(&(&source.id, &turn, input_id, &commit.commit))
                .expect("encode the completed turn checkpoint");
            std::fs::write(root.join("checkpoint.json"), checkpoint).expect("record checkpoint");

            source
                .await_idle(TURN_PATIENCE)
                .await
                .expect("thread is idle");
            source
                .start_turn(&TurnSpec {
                    prompt: prompt_of("stalled"),
                    ..TurnSpec::default()
                })
                .await
                .expect("stalled turn starts");
            std::fs::write(tree.path.join("tracked.txt"), "partial edit\n")
                .expect("write the incomplete edit");
            std::fs::write(tree.path.join("untracked.txt"), "unfinished\n")
                .expect("write the incomplete file");
            std::fs::write(root.join("stalled"), []).expect("mark the partial worktree");
            std::future::pending::<()>().await;
        });
    }

    /// A process kill leaves behind the completed input and worktree checkpoint.
    /// The new server reads the input cold before the test-only fork validates
    /// stored history and the restored working directory.
    #[cfg(unix)]
    #[test]
    fn a_thread_is_forked_at_a_recorded_turn_after_a_process_kill() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};

        crate::testing::on_codex_runtime(async {
            let scratch = tempfile::tempdir().expect("isolated fixture directory");
            let root = std::fs::canonicalize(scratch.path()).expect("resolved fixture directory");
            let repo = crate::git::Git::find()
                .expect("git")
                .init_bare(&root.join("source.git"))
                .expect("test repository");
            let output = repo.run(&["mktree"], Some(Vec::new())).expect("base tree");
            let tree = std::str::from_utf8(&output)
                .expect("base tree id")
                .trim_end();
            let output = repo
                .run(
                    &[
                        "-c",
                        "user.name=Atomic",
                        "-c",
                        "user.email=atomic@localhost",
                        "commit-tree",
                        "--no-gpg-sign",
                        "-m",
                        "Base",
                        tree,
                    ],
                    None,
                )
                .expect("base commit");
            let base = std::str::from_utf8(&output)
                .expect("base commit id")
                .trim_end();
            repo.create_ref("refs/heads/main", base).expect("base ref");

            let gate = root.join("never");
            let model = FakeModel::respond(move |request| fork_model_reply(request, &gate))
                .await
                .expect("fake model");
            let mut holder = ForkHolder(
                Command::new(std::env::current_exe().expect("test binary"))
                    .args([
                        "--ignored",
                        "--exact",
                        "codex::app_server::tests::recorded_turn_fork_holder",
                        "--nocapture",
                    ])
                    .env("ATOMIC_TEST_FORK_ROOT", &root)
                    .env("ATOMIC_TEST_FORK_BASE", base)
                    .env("ATOMIC_TEST_FORK_MODEL", model.base_url())
                    .env_remove("ATOMIC_FAILPOINT")
                    .env_remove("ATOMIC_FAILPOINT_LOG")
                    .env_remove("ATOMIC_FAILPOINT_PANIC")
                    .stdin(Stdio::null())
                    .spawn()
                    .expect("launch the holder"),
            );

            tokio::time::timeout(TURN_PATIENCE, async {
                loop {
                    assert!(
                        holder.0.try_wait().expect("holder status").is_none(),
                        "the holder exited before reaching the incomplete turn"
                    );
                    let dirty = root
                        .join("stalled")
                        .try_exists()
                        .expect("inspect crash marker");
                    if dirty && call_of(&model, 1, "stalled").is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("holder stalled in the model");
            assert_eq!(model.calls(), 2, "completed call and in-flight call");

            holder.0.kill().expect("kill the holder");
            let killed = holder.0.wait().expect("reap the holder");
            assert_eq!(killed.signal(), Some(libc::SIGKILL));

            let bytes = std::fs::read(root.join("checkpoint.json")).expect("completed checkpoint");
            let (source, turn, input_id, commit): (String, String, String, String) =
                serde_json::from_slice(&bytes).expect("decode completed checkpoint");
            let worktrees = fork_worktrees(&root);
            let path = worktrees.path("fork", "turn");
            assert_eq!(
                std::fs::read_to_string(path.join("tracked.txt")).expect("dirty edit"),
                "partial edit\n"
            );
            assert!(
                path.join("untracked.txt")
                    .try_exists()
                    .expect("inspect dirty file")
            );
            let tree = worktrees
                .prepare("fork", "turn", &commit)
                .expect("restore checkpoint worktree");
            let git = crate::git::Git::find().expect("git");
            let checkout = git.checkout_at(&tree.path).expect("restored checkout");
            let worktree = git.worktree(checkout.git_dir, &tree.path);
            assert_eq!(
                worktree.resolve_commit("HEAD").expect("restored commit"),
                commit
            );
            assert_eq!(
                std::fs::read_to_string(tree.path.join("tracked.txt")).expect("restored file"),
                "completed edit\n"
            );
            assert!(
                worktree
                    .run(&["status", "--porcelain=v1", "--untracked-files=all"], None)
                    .expect("restored worktree status")
                    .is_empty()
            );

            let home = root.join("codex");
            ON_DISK
                .lock()
                .expect("homes kept on disk")
                .push(home.clone());
            let server = hosted(&home, &model).await;
            let client = Client::connect(server.socket(), Answers::Refuse)
                .await
                .expect("a client");
            let guest = Client::connect(server.socket(), Answers::Refuse)
                .await
                .expect("a separate public client");
            let observed = server
                .observe_turn(&source, &input_id)
                .await
                .expect("inspect the completed input on the fresh server")
                .expect("the exact input survives the holder's death");
            assert_eq!(observed.thread_id, source);
            assert_eq!(observed.input_id, input_id);
            assert_eq!(observed.turn_id, turn);
            assert_eq!(observed.status, HostedTurnStatus::Completed);
            let loaded = client
                .request("thread/loaded/list", json!({}))
                .await
                .expect("list loaded threads after the cold observation");
            assert!(
                !loaded["data"]
                    .as_array()
                    .expect("loaded thread IDs")
                    .contains(&json!(&source)),
                "observing the saved input left its thread unloaded"
            );
            assert_eq!(model.calls(), 2, "cold observation did not call the model");

            let fork_request = fork_params(&source, &turn, Some(&tree.path));
            for (method, params) in [
                ("thread/fork", fork_request.clone()),
                (
                    "thread/resume",
                    json!({ "threadId": &source, "cwd": &tree.path }),
                ),
            ] {
                let refused = guest
                    .request(method, params)
                    .await
                    .expect_err("a public client cannot restore persisted history");
                assert!(
                    format!("{refused:#}").contains(RELOAD_REFUSED),
                    "{refused:#}"
                );
            }

            let fork = fork_at(&server, &client, &source, &turn, Some(&tree.path))
                .await
                .expect("fork through the durable turn");
            let refused = guest
                .request("thread/fork", fork_request)
                .await
                .expect_err("the fixture exception was consumed by its fork");
            assert!(
                format!("{refused:#}").contains(RELOAD_REFUSED),
                "{refused:#}"
            );
            let (retry, answer) = run_turn_on(&server, &client, &fork, "retry-one").await;
            assert_eq!(answer, Some(answer_of("retry-one")));
            assert_eq!(model.calls(), 3, "the checkpointed call was not repeated");
            let call = call_of(&model, 2, "retry-one").expect("recovered model call");
            assert_fork_transcript(&call, &["one"], "retry-one");
            let (turns, read) = turns_of(&client, &fork).await;
            assert_eq!(
                turns,
                [turn, retry],
                "only the completed turn and the retry survived"
            );
            assert!(!read.contains(&prompt_of("stalled")) && !read.contains(&answer_of("stalled")));
            lose(&server).await;
        });
    }

    /// An atom's thread on the hosted server, its threads kept in memory, is
    /// forked at a recorded turn: the fork holds that turn and those before
    /// it and nothing after, and so does the model call of a turn on it; a
    /// fork at the last completed turn holds nothing of a turn interrupted
    /// midway. Once the server is gone, nothing is left to fork.
    #[test]
    fn a_thread_forked_at_a_recorded_turn_holds_only_what_came_before() {
        crate::testing::on_codex_runtime(fork_at_a_recorded_turn(Store::Memory));
    }

    /// The same with the threads written to Codex's local store: its server
    /// stops with the model call in flight, and a server started afresh on
    /// the same home forks the thread at the last completed turn.
    #[test]
    fn a_thread_written_down_is_forked_at_a_recorded_turn_by_a_new_server() {
        crate::testing::on_codex_runtime(fork_at_a_recorded_turn(Store::Disk));
    }
}
