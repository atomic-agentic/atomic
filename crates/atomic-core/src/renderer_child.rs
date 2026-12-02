// SPDX-License-Identifier: Apache-2.0
//! The renderer's child process: a module graph its host hands it, run on the
//! V8 that atomic embeds through `deno_core`, with no Deno installation and
//! none of Deno's extensions.
//!
//! atomic starts itself with [`CHILD_ARG`] and a cleared environment. The
//! first line on stdin is the bootstrap: the graph (JavaScript source for each
//! `atomic-renderer:///` module, and the entry) and the values `process.env`
//! holds. After it, stdin and stdout carry the channel to the host, one JSON
//! value per line, and stderr takes the console.
//!
//! The child has these operations and no others: receive one line from
//! stdin, send one line to stdout, print to stderr, read a monotonic clock,
//! and convert UTF-8. Timers are `deno_core`'s own. The prelude
//! (`renderer_child/prelude.js`) keeps private references to them, gives the
//! modules a frozen `process.env`, timers, `queueMicrotask`, a console,
//! `performance.now`, `TextEncoder` and `TextDecoder`, and removes `Deno` and
//! `__bootstrap`, which reach the operations. Strings cannot be compiled as
//! code. The loader serves only the graph: an import of anything else, and
//! every dynamic import, is refused, so there is no filesystem, network,
//! environment or process to reach, and nothing to grant or deny.
use deno_core::{
    JsRuntime, ModuleLoadOptions, ModuleLoadReferrer, ModuleLoadResponse, ModuleLoader,
    ModuleSource, ModuleSourceCode, ModuleSpecifier, ModuleType, OpState, PollEventLoopOptions,
    ResolutionKind, RuntimeOptions, error::ModuleLoaderError, op2, v8,
};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

mod confinement;

/// Private entry for authored modules that must run inside the OS sandbox.
pub const CONFINED_CHILD_ARG: &str = "__atomic-confined-renderer";

/// The argument that makes the atomic binary serve as a renderer child.
pub const CHILD_ARG: &str = "__atomic-renderer";

/// The URL scheme the graph's modules are keyed by.
pub const SCHEME: &str = "atomic-renderer";

/// What the modules may use, installed before any of them runs.
const PRELUDE: &str = include_str!("renderer_child/prelude.js");

/// The V8 heap the child may use; its ArrayBuffers may hold as much again.
const HEAP_LIMIT: usize = 512 * 1024 * 1024;

/// The largest bootstrap line, in bytes.
pub(crate) const BOOTSTRAP_LIMIT: usize = 64 * 1024 * 1024;

/// The largest message on the channel, in bytes, without its newline.
pub const CHANNEL_MESSAGE_LIMIT: usize = 8 * 1024 * 1024;

/// Lines read from stdin and not yet received.
const INBOUND_LINES: usize = 16;

/// What the host sends before the channel opens.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    /// The URL of the module that runs.
    pub entry: String,
    /// JavaScript source for each module, keyed by `atomic-renderer:///` URL.
    pub modules: BTreeMap<String, String>,
    /// What `process.env` holds.
    pub env: BTreeMap<String, String>,
    /// Source maps captured by the host, keyed by emitted module URL.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_maps: BTreeMap<String, String>,
}

/// Serves as a renderer child and exits, when the binary was started with
/// [`CHILD_ARG`]. It lives apart from the compiler's dispatch, whose source is
/// part of the compiler's build identity.
pub fn dispatch() {
    let arg = std::env::args_os().nth(1);
    if arg.as_deref() == Some(CHILD_ARG.as_ref()) {
        std::process::exit(serve());
    } else if arg.as_deref() == Some(CONFINED_CHILD_ARG.as_ref()) {
        std::process::exit(serve_with_confinement(true));
    }
}

/// Serves as a renderer child on stdin and stdout and returns the exit
/// status: 0 when the entry and the work it started finish,
/// [`crate::child_exit::HEAP`] or [`crate::child_exit::BUFFERS`] at its heap
/// limit or ArrayBuffer budget, and 1 with the reason on stderr when the
/// bootstrap is invalid or the graph fails to load or throws.
pub fn serve() -> i32 {
    serve_with_confinement(false)
}

fn serve_with_confinement(confined: bool) -> i32 {
    let status = match bootstrap().and_then(|(bootstrap, stdin)| run(bootstrap, stdin, confined)) {
        Ok(()) => 0,
        Err(Stop::Heap) => {
            crate::log_line!("the renderer reached its V8 heap limit");
            crate::child_exit::HEAP
        }
        Err(Stop::Buffers) => {
            crate::log_line!("the renderer reached its ArrayBuffer budget");
            crate::child_exit::BUFFERS
        }
        Err(Stop::Failed(message)) => {
            crate::log_line!("{message}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    status
}

/// Why the child ended without finishing.
enum Stop {
    /// The near-heap-limit callback ended it.
    Heap,
    /// Its ArrayBuffers asked for more than their budget.
    Buffers,
    /// The bootstrap was invalid, or the graph failed to load or threw.
    Failed(String),
}

/// stdin, buffered: the bootstrap is read from it, then the channel.
type Input = std::io::BufReader<std::io::Stdin>;

/// Reads and checks the bootstrap line, and returns it with the rest of stdin.
fn bootstrap() -> Result<(Bootstrap, Input), Stop> {
    let failed = |message: String| Stop::Failed(format!("bad renderer bootstrap: {message}"));
    let mut stdin = std::io::BufReader::new(std::io::stdin());
    let mut line = Vec::new();
    (&mut stdin)
        .take(BOOTSTRAP_LIMIT as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| failed(e.to_string()))?;
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.len() > BOOTSTRAP_LIMIT {
        return Err(failed("it is larger than its limit".to_owned()));
    }
    let bootstrap: Bootstrap = serde_json::from_slice(&line).map_err(|e| failed(e.to_string()))?;
    let prefix = format!("{SCHEME}:///");
    if let Some(url) = bootstrap
        .modules
        .keys()
        .find(|url| !url.starts_with(&prefix))
    {
        return Err(failed(format!("{url} is not an {prefix} URL")));
    }
    if !bootstrap.modules.contains_key(&bootstrap.entry) {
        return Err(failed(format!(
            "the entry {} is not in the graph",
            bootstrap.entry
        )));
    }
    Ok((bootstrap, stdin))
}

/// Serves only the graph's modules, and refuses dynamic imports.
struct Loader {
    modules: BTreeMap<String, String>,
    source_maps: BTreeMap<String, String>,
}

impl ModuleLoader for Loader {
    fn get_source_map(&self, file_name: &str) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.source_maps
            .get(file_name)
            .map(|map| map.as_bytes().into())
    }

    fn resolve(
        &self,
        specifier: &str,
        referrer: &str,
        kind: ResolutionKind,
    ) -> Result<ModuleSpecifier, ModuleLoaderError> {
        if matches!(kind, ResolutionKind::DynamicImport) {
            return Err(ModuleLoaderError::generic(
                "dynamic imports are disabled in the renderer",
            ));
        }
        let url =
            deno_core::resolve_import(specifier, referrer).map_err(ModuleLoaderError::from_err)?;
        if !self.modules.contains_key(url.as_str()) {
            return Err(ModuleLoaderError::generic(format!(
                "uncaptured module: {url}"
            )));
        }
        Ok(url)
    }

    fn load(
        &self,
        url: &ModuleSpecifier,
        _: Option<&ModuleLoadReferrer>,
        _: ModuleLoadOptions,
    ) -> ModuleLoadResponse {
        ModuleLoadResponse::Sync(
            self.modules
                .get(url.as_str())
                .map(|source| {
                    ModuleSource::new(
                        ModuleType::JavaScript,
                        ModuleSourceCode::String(source.clone().into()),
                        url,
                        None,
                    )
                })
                .ok_or_else(|| {
                    ModuleLoaderError::generic(format!("the renderer has no module {url}"))
                }),
        )
    }
}

/// The lines stdin delivers after the bootstrap, each a message or the reason
/// the channel failed; none once the host closes it.
struct Inbound(tokio::sync::mpsc::Receiver<Result<String, String>>);

/// Reads the channel's lines from stdin on a thread of its own, so a receive
/// waits without holding the event loop.
fn read_lines(mut stdin: Input, lines: tokio::sync::mpsc::Sender<Result<String, String>>) {
    loop {
        let mut line = Vec::new();
        let read = (&mut stdin)
            .take(CHANNEL_MESSAGE_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line);
        let message = match read {
            Ok(0) => return,
            Ok(_) => {
                if line.last() == Some(&b'\n') {
                    line.pop();
                }
                if line.len() > CHANNEL_MESSAGE_LIMIT {
                    Err("a message from the host is larger than its limit".to_owned())
                } else {
                    String::from_utf8(line)
                        .map_err(|_| "a message from the host is not UTF-8".to_owned())
                }
            }
            Err(error) => Err(format!("cannot read the channel from the host: {error}")),
        };
        let failed = message.is_err();
        if lines.blocking_send(message).is_err() || failed {
            return;
        }
    }
}

/// The next line from the host, without its newline, or null once the host
/// has closed the channel. One receive at a time.
#[op2]
#[string]
async fn op_renderer_recv(
    state: Rc<RefCell<OpState>>,
) -> Result<Option<String>, ModuleLoaderError> {
    let taken = state.borrow_mut().try_take::<Inbound>();
    let Some(mut inbound) = taken else {
        return Err(ModuleLoaderError::generic(
            "the renderer is already waiting for a message from the host",
        ));
    };
    let next = inbound.0.recv().await;
    state.borrow_mut().put(inbound);
    match next {
        None => Ok(None),
        Some(Ok(line)) => Ok(Some(line)),
        Some(Err(message)) => Err(ModuleLoaderError::generic(message)),
    }
}

/// Writes one line to the host and flushes it.
#[op2(fast)]
fn op_renderer_send(#[string] line: &str) -> Result<(), ModuleLoaderError> {
    if line.len() > CHANNEL_MESSAGE_LIMIT {
        return Err(ModuleLoaderError::generic(
            "a message to the host is larger than its limit",
        ));
    }
    if line.contains(['\n', '\r']) {
        return Err(ModuleLoaderError::generic(
            "a message to the host is one line",
        ));
    }
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(line.as_bytes())
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|e| ModuleLoaderError::generic(format!("cannot write to the host: {e}")))
}

/// Writes redacted console text to stderr.
#[op2(fast)]
fn op_renderer_print(state: &mut OpState, #[string] text: &str) {
    // Keep the writer across calls so separate console lines can form a key block.
    let output = state.borrow_mut::<crate::redact::Lines>();
    let _ = output
        .write_all(text.as_bytes())
        .and_then(|()| output.flush());
}

/// When the child started.
static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since the child started, from a monotonic clock.
#[op2(fast)]
fn op_renderer_now() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// `text` as UTF-8 bytes.
#[op2]
#[buffer]
fn op_renderer_encode(#[string] text: String) -> Vec<u8> {
    text.into_bytes()
}

/// UTF-8 `bytes` as text, a leading byte order mark dropped and invalid
/// sequences replaced.
#[op2]
#[string]
fn op_renderer_decode(#[buffer] bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)).into_owned()
}

fn extension() -> deno_core::Extension {
    deno_core::Extension {
        name: "atomic_renderer",
        ops: std::borrow::Cow::Owned(vec![
            op_renderer_recv(),
            op_renderer_send(),
            op_renderer_print(),
            op_renderer_now(),
            op_renderer_encode(),
            op_renderer_decode(),
        ]),
        ..Default::default()
    }
}

fn run(bootstrap: Bootstrap, stdin: Input, confined: bool) -> Result<(), Stop> {
    START.get_or_init(Instant::now);
    let failed =
        |error: &dyn std::fmt::Display| Stop::Failed(format!("the renderer failed: {error}"));
    let env = serde_json::to_string(&bootstrap.env).map_err(|e| failed(&e))?;
    let entry = ModuleSpecifier::parse(&bootstrap.entry).map_err(|e| failed(&e))?;
    let source = bootstrap
        .modules
        .get(&bootstrap.entry)
        .cloned()
        .ok_or_else(|| Stop::Failed("the renderer has no entry".to_owned()))?;
    let (lines, inbound) = tokio::sync::mpsc::channel(INBOUND_LINES);
    std::thread::spawn(move || read_lines(stdin, lines));
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| Stop::Failed(format!("cannot start the renderer: {e}")))?;
    let _entered = tokio.enter();
    // ArrayBuffer contents live outside the V8 heap; the budget bounds them.
    let (allocator, budget) = crate::buffer_budget::bounded(HEAP_LIMIT);
    let mut runtime = JsRuntime::new(RuntimeOptions {
        module_loader: Some(Rc::new(Loader {
            modules: bootstrap.modules,
            source_maps: bootstrap.source_maps,
        })),
        extensions: vec![extension()],
        create_params: Some(
            v8::CreateParams::default()
                .heap_limits(0, HEAP_LIMIT)
                .array_buffer_allocator(allocator),
        ),
        ..Default::default()
    });
    runtime.op_state().borrow_mut().put(Inbound(inbound));
    runtime
        .op_state()
        .borrow_mut()
        .put(crate::redact::stderr_lines());
    // `eval` and `new Function` compile strings; the renderer runs its graph
    // and nothing else.
    {
        let context = runtime.main_context();
        deno_core::scope!(scope, &mut runtime);
        v8::Local::new(scope, context).set_allow_generation_from_strings(false);
    }
    // At the heap limit the child is ended, given room to unwind rather than
    // abort, and reported as the limit it hit.
    let exhausted = Arc::new(AtomicBool::new(false));
    let handle = runtime.v8_isolate().thread_safe_handle();
    let flag = exhausted.clone();
    runtime.add_near_heap_limit_callback(move |current, initial| {
        flag.store(true, Ordering::Release);
        handle.terminate_execution();
        current
            .saturating_add(initial / 4)
            .min(initial.saturating_mul(2))
            .max(current)
    });
    let verdict = |error: Option<&dyn std::fmt::Display>| -> Result<(), Stop> {
        if budget.refused() {
            return Err(Stop::Buffers);
        }
        if exhausted.load(Ordering::Acquire) {
            return Err(Stop::Heap);
        }
        error.map_or(Ok(()), |error| Err(failed(error)))
    };
    if let Err(error) = runtime.execute_script(
        "atomic:renderer-prelude",
        format!("{PRELUDE}(globalThis.Deno.core, {env});"),
    ) {
        return verdict(Some(&error));
    }
    if confined {
        confinement::install()
            .map_err(|e| Stop::Failed(format!("cannot confine the renderer: {e}")))?;
    }
    let result = tokio.block_on(async {
        let id = runtime
            .load_main_es_module_from_code(&entry, source)
            .await?;
        let evaluated = runtime.mod_evaluate(id);
        runtime
            .run_event_loop(PollEventLoopOptions::default())
            .await?;
        evaluated.await
    });
    verdict(result.as_ref().err().map(|e| e as &dyn std::fmt::Display))
}
