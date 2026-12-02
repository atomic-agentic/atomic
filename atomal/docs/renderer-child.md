# Embedded renderer child

`atomic __atomic-renderer` is Atomic's private renderer entry point. The
native integration harness runs it and exercises journal recovery through
Durare. **Verified** paragraphs describe existing code and fixtures.
**Proposed** paragraphs specify the remaining production host wiring and
child requirements.
[Native recovery tests](../../crates/atomic/tests/renderer_durare_recovery.rs).

## Process and confinement

**Verified.** The build links one V8 (152.2.0) and embeds `deno_core` 0.413.0
through `deno_v8` 0.5.0. The capability-free renderer child uses
`deno_core` with a small dedicated extension. Existing script execution
uses the separate `deno_runtime` integration. The binary dispatches private
engine arguments before parsing its regular CLI. The compiler resolves its
executable with `current_exe`. The shared compiler dispatcher handles
`__atomic-compiler` and `__atomic-helper`, and the renderer has its own
dispatcher.
[Reference build](../../docs/reference/reference-build.md#L28),
[vendored bindings](../../third_party/deno/README.md#L24),
[binary dispatch](../../crates/atomic/src/main.rs#L325),
[renderer runtime](../../crates/atomic-core/src/renderer_child.rs),
[script runtime dependencies](../../crates/atomic-core/Cargo.toml#L132),
[compiler command](../../crates/atomic-core/src/compiler_host.rs#L56),
[compiler and helper dispatch](../../crates/atomic-core/src/compiler_host.rs#L67).

**Verified.** The plain Deno fixture clears the child's environment, supplies
a cache location, and can preload a frozen `process.env` with
`NODE_ENV=production`. The fixture succeeds with zero permission grants and
the preload. Its literal dynamic import loads the local `deno.json`, although
a computed import of a different local file is refused. Literal module
specifiers can make files readable to the Deno process available through its
module graph even when other reads require permission.
[Fixture launch](../src/channel/parent.ts#L102),
[environment shim](../src/channel/env_shim.ts#L12),
[zero-grant test](../src/channel/channel_test.ts#L66),
[literal and computed import test](../src/channel/channel_test.ts#L80).

**Proposed.** After opening project state and resolving the bead's pinned
graph, the production Rust host re-execs its own absolute binary through
the existing `__atomic-renderer` entry point in `atomic-core`. Give the
child private stdin, stdout and stderr pipes, a neutral working directory
and a cleared OS environment. Only explicitly selected, non-secret native
supervision metadata may be inherited. Pass the graph and JavaScript
configuration through the bootstrap stream. Start V8 only after confinement and
limits are installed and the bootstrap is validated.

Use the launcher and artifact roles in the Rust host design. For the
embedded path, Atomic itself is the executable and the captured graph is the
versioned artifact. The standalone Deno executable serves the TypeScript
reference adapter.
[Rust host startup](rust-host.md#L31).

The child runs React, the renderer, agent modules and the result cache for one
pinned bead version and claim. The host owns the database, leases, journal,
effect ledger, durable timers, credentials and model I/O. Agent code gets
captured modules, the configured globals and the renderer API. Reads and
requests that touch the world use typed host calls. The host validates the
method and parameters and derives authority from the launcher's bound session
and current lease. Imports have no filesystem fallback. Even an absolute
literal import is subject to the captured graph's allowlist. The OS policy
independently restricts what files the native process can read.
[Host interface](../src/host.ts#L1).

**Verified.** The existing compiler and helper launchers clear the
environment, pipe stdio and use a new Unix session with no controlling
terminal. The compiler applies `RLIMIT_DATA` on Linux, `RLIMIT_CPU` on Unix,
and `RLIMIT_CORE=0`. The parent watches physical footprint on macOS. The
macOS supervisor makes a native thread stop the child on parent loss. The
Linux exec runner has a best-effort kernel parent-death signal.
[Compiler spawn](../../crates/atomic-core/src/compiler_process.rs#L57),
[Unix session](../../crates/atomic-core/src/compiler_process.rs#L480),
[resource limits](../../crates/atomic-core/src/compiler_host/limits.rs#L23),
[macOS memory watch](../../crates/atomic-core/src/child_memory.rs#L75),
[supervision socket](../../crates/atomic-core/src/worker_lifetime.rs#L25),
[native watchdog](../../crates/atomic-core/src/worker_lifetime.rs#L98),
[Linux parent-death setup](../../crates/atomic-exec/src/process.rs#L2100).

**Verified.** `ExecSandbox` confines commands on Linux and macOS. It builds
from a read-only permission profile and can grant specific write roots or deny
specific paths. Its Linux launcher uses the sandbox helper with bubblewrap.
Its macOS launcher uses Seatbelt. These are command launch paths. The embedded
compiler and helper use their own worker launchers.
[Supported platforms](../../crates/atomic-core/src/codex.rs#L4289),
[profile construction](../../crates/atomic-core/src/codex.rs#L4365),
[Seatbelt transform](../../crates/atomic-core/src/codex.rs#L4494),
[Linux launch](../../crates/atomic-core/src/codex.rs#L4650),
[helper worker launch](../../crates/atomic-core/src/helper_runtime/process.rs#L164).

**Proposed.** Reuse the platform launchers through `atomic-exec` with a
renderer-specific policy. Grant read access only to the executable and
required OS runtime files. Deny writable host roots, private state, home and
credential stores, source trees, network and host sockets. In particular, a
read-only command profile alone does not implement the read allowlist. Require
OS enforcement against subprocess creation and further executable launches
after the trusted re-exec, with the thread creation needed by V8 and the native
readers still allowed. Close unexpected inherited handles and keep the
detached session. Confirm read and subprocess enforcement through the actual
wrapped launch before admitting agent code. Refuse startup if the platform,
launcher or confinement setup cannot supply the profile.

Reuse limit and exit classification primitives. Keep the data or footprint
limit and disable core dumps. Give the child a finite renderer-specific
process CPU budget and bound initial load, pipe stalls and individual calls.
Supervise process exit independently of the V8 event loop. Prove that
parent-loss monitoring still reaches the actual worker through the sandbox
launcher, including during a busy JS loop. On macOS verify supervisor FD
inheritance and the expected parent identity across the wrapper. On Linux
verify a reliable parent-death mechanism for the complete launch chain. Kill
and reap on failed startup, limit violations or shutdown.
[Worker status codes](../../crates/atomic-core/src/child_exit.rs#L5),
[macOS parent check](../../crates/atomic-core/src/worker_lifetime.rs#L68),
[host lifecycle design](rust-host.md#L53).

## Runtime and prelude

**Verified.** The compiler builds a `JsRuntime` on current-thread Tokio,
installs an extension, and bounds the V8 heap and ArrayBuffer backing stores.
Its bridge takes references to selected ops and `core.createTimer`, strips
bootstrap internals and several V8 memory features, and then replaces
`Deno` with a compiler-specific shim. Its host code supplies stderr console,
UTF-8 codecs, a clock and timers. The helper strips `Deno` entirely and
disables string code generation.
[Compiler runtime](../../crates/atomic-core/src/compiler_host.rs#L403),
[compiler bridge](../../crates/atomic-core/src/compiler_host.rs#L258),
[compiler globals](../../crates/atomic-core/src/compiler_host/host.js#L26),
[compiler timers](../../crates/atomic-core/src/compiler_host/host.js#L143),
[helper stripping](../../crates/atomic-core/src/helper_runtime.rs#L276),
[helper code generation](../../crates/atomic-core/src/helper_runtime.rs#L490).

**Proposed.** Run one `JsRuntime` on a current-thread Tokio runtime with
timers enabled. Install one renderer extension on top of `deno_core`. The
following are the Rust signatures before op annotations. Only the trusted
bootstrap holds the raw channel and monotonic-clock functions.

```rust
async fn op_renderer_recv(
    state: Rc<RefCell<OpState>>,
) -> Result<Option<String>, JsErrorBox>;

async fn op_renderer_send(
    state: Rc<RefCell<OpState>>,
    line: String,
) -> Result<(), JsErrorBox>;

fn op_renderer_print(state: &mut OpState, text: &str);
fn op_renderer_now(state: &OpState) -> f64;
fn op_renderer_encode(text: String) -> Vec<u8>;
fn op_renderer_decode(bytes: &[u8], fatal: bool) -> Result<String, JsErrorBox>;
```

- `recv` awaits one UTF-8 line without its delimiter. A dedicated native
  stdin reader uses bounded framing and forwards lines over a bounded Tokio
  channel. The op returns `None` on clean EOF and an error for I/O, invalid
  UTF-8 or a size violation. The receive loop has one outstanding read.
  Release the `OpState` borrow before awaiting.
- `send` enqueues one validated line without a delimiter. A dedicated native
  stdout writer appends LF, writes the frame and flushes it. The op completes
  on the writer's acknowledgement and rejects a broken pipe. Bound the
  queue by count and bytes, and fail the session if it cannot make progress.
- `print` synchronously offers a bounded diagnostic to a nonblocking stderr
  queue. A separate writer drains it, and the host drains stderr even after
  its retained diagnostics reach their cap. Apply a truncation or drop limit
  for log floods. Stdout is reserved for protocol frames.
- `now` returns monotonic milliseconds since the runtime's start for internal
  scheduling. The codecs synchronously convert UTF-8 in memory. Support fatal
  decode errors. Keep BOM handling and incremental state in the decoder
  wrapper if reusing the shared streaming decoder. The native pipe reader
  decodes complete frames, including frames split across reads.

**Proposed.** The trusted prelude closes over the ops and core timer functions
before any module from the graph runs. Remove `Deno`, `__bootstrap`, builtin
console and any temporary op bindings. Remove `WebAssembly` and
`SharedArrayBuffer`. Guard the `ArrayBuffer` constructor and remove resizing
and other paths that could allocate outside the backing-store budget. Disable
string code generation. Install no filesystem, network, OS environment or
process APIs, workers, crypto or inspector. Refuse internal extension
specifiers from graph modules. Verify that agent dependencies cannot recover
raw ops through built-in modules, globals or constructor aliases.
Capture protocol serialization and dispatch functions before author modules
can alter JavaScript globals or prototypes.
[Core module checks](../../third_party/deno/deno_core/modules/map.rs#L1448).

Define a fixed, frozen `process` with only a null-prototype, frozen `env`
from the host's allowlist. Bootstrap the first capture with
`NODE_ENV: "production"` and let other names resolve to `undefined`. Keep
`queueMicrotask`. Expose stderr-only `console`, `TextEncoder` and
`TextDecoder`. Build `setTimeout` and `clearTimeout` on private
`core.createTimer` and `core.cancelTimer` handles. Add `setImmediate` and
`clearImmediate` as short macrotask scheduling and cancellation, with a
bound on live timers. The pinned scheduler selects `setImmediate` when
available. Leave `MessageChannel` absent unless an updated scheduler or
renderer actually requires an in-memory implementation. The renderer's
ephemeral scheduler timers have no journal role.
[Core timer handles](../../third_party/deno/deno_core/02_timers.js#L337),
[scheduler pin](../deno.lock#L42),
[reconciler host scheduling](../src/renderer/host_config.ts#L442).

Install a temporary `performance` backed by the private monotonic clock.
Evaluate the trusted React, reconciler and scheduler modules before loading
the agent entry or any author dependencies. After this preload, replace the
global `performance` object with a throwing facade. The scheduler retains
its original object, which must stay private. Install throwing
`Date.now()`, `Date()`, argument-free `new Date()` and `Math.random()`
before loading the agent. Preserve explicit time conversions and pin the
default locale and time zone. Remove or guard equivalent time reads through
`Temporal.Now` and implicit-date `Intl` formatting. Keep the scheduler's
clock-bearing exports private to trusted edges. Bind the scheduler timers
lexically in trusted module factories and in the renderer adapter, including
call sites that look them up after preload. Replace the corresponding
global timer functions with throwing stubs before author evaluation.
Verify these restrictions at top-level import and across render, retries
and callbacks. Durable waits and time inputs come from the host.
[Existing helper clock treatment](../../crates/atomic-core/src/helper_runtime.rs#L310),
[implicit-date and Temporal paths](../../crates/atomic-core/src/helper_runtime.rs#L384).

## Capturing and loading the graph

**Verified.** The spike has a frozen version 5 lock. Runtime roots include
`react` 19.2.0 and its `react/jsx-runtime` subpath,
`react-reconciler` 0.33.0 and its `constants.js` subpath, and
`zod` 4.1.12 when used. The lock resolves the reconciler's React peer to
19.2.0 and its scheduler dependency to 0.27.0. It also locks
`@types/react` 19.2.2 and `csstype` 3.2.4 for typing, and JSR
`@std/assert` 1.0.14 and `@std/internal` 1.0.14 for tests. The runtime
graph contains the reachable executable files for its entries. Type-only
dependencies belong in check-time inputs and test dependencies belong in
test captures when referenced.
[Import map and JSX settings](../deno.json#L5),
[frozen lock setting](../deno.json#L20),
[JSR lock entries](../deno.lock#L11),
[npm lock entries and integrities](../deno.lock#L22).

**Verified.** The compiler's oxc TypeScript transpile path uses
`SourceType::ts()`, rewrites supplied import edges and emits a source map.
The helper capture is a digestible map of synthetic URLs to transpiled
JavaScript with an entry. Its loader resolves captured modules and refuses
dynamic imports. These are implementation patterns for the renderer.
[oxc transpile](../../crates/atomic-compiler/src/typescript.rs#L54),
[helper graph](../../crates/atomic-core/src/helper_runtime.rs#L63),
[helper loader](../../crates/atomic-core/src/helper_runtime.rs#L207).

The native host can lower captured MDX with bundled `@mdx-js/mdx` 3.1.1 in
the bounded helper process. It emits JavaScript using the automatic React JSX
runtime, reports static imports and re-exports, and rewrites bindings supplied
for each module. The host sends the emitted source and its source map to the
renderer under the module’s logical URL. The standalone Linux CLI starts a supervised child with a private stdio
channel. Its seccomp allowlist applies to all renderer threads before the
authored graph loads. The standalone graph includes the renderer SDK, Zod and
the automatic React JSX runtime. The host owns the journal claim and endpoint,
checks tool arguments and checks the child’s settlement against the journal.
General dependency resolution and the macOS launcher are still pending.
[Native MDX compiler](../../crates/atomic-core/src/renderer_mdx.rs)

**Proposed.** Capture once at check time for each accepted bead code version.
Resolve the checked source tree, entry points, import map and frozen lock
before following imports. Only declared source roots, trusted runtime assets
and locked registry dependencies can contribute modules. Resolve npm package
exports, subpaths, dependency and peer instances using fixed production
conditions. Use the host's configured registry access to fetch missing bytes.
Verify each npm archive against the locked integrity before extracting it.
For JSR, verify the version manifest against the lock integrity and each
captured file against the manifest checksum. Cache verified inputs by digest.
Reject inconsistent pins, missing edges, integrity or fetch failures, path
escapes and unsupported formats. Bound downloads and extraction. Extract
ordinary files confined to the package root and run no lifecycle scripts.

Compile MDX to TSX on the host with a pinned compiler in a restricted
check-time worker. Extract and validate frontmatter as data if present. Run
oxc with TSX parsing and the automatic React JSX transform for TSX, including
MDX output. Resolve generated JSX-runtime imports using the same frozen
graph. Transpile TS and capture JS as applicable. Validate static imports,
re-exports and CommonJS edges after transformation. Refuse computed
dependency discovery and unsupported loaders at check time. Preserve source
maps with the emitted modules.

Wrap captured CommonJS files as factories operating on
`module`, `exports` and a module-local `require`. Resolve synchronous
`require` by caller and spelling in a generated edge table. Cache a
`module` before evaluating its factory so shared identity and cycles work.
Provide ESM facades with a default export and the named exports the
validated graph uses. Keep one React instance across the JSX runtime and
reconciler. Bind fixed package conditions to the production shim. Unmatched
requires and Node built-ins such as `node:fs` are errors. There is no global
`require`.

Record a manifest with format version, logical entry and module IDs, source
and lock digests, resolved edges, module digests, production environment
settings and the compiler/bootstrap version. Hash its canonical encoding
with SHA-256. Store the manifest and content-addressed module blobs in the
project's private state, and publish a bead-version-to-graph-digest mapping
only after a complete capture verifies. Retain graphs needed by resumable
versions. At launch, open the recorded digest, verify the manifest and
blobs, and send the bounded manifest and required bytes to the child. A
missing or invalid graph fails startup.
[Project private state](../../crates/atomic-core/src/state.rs#L445).

The renderer loader resolves against the graph's `(referrer, specifier)`
table and loads by canonical synthetic URL from immutable in-memory bytes.
Enforce edge roles for internal scheduling and transport modules. Reject
unlisted edges at resolution and invalid or unlisted URLs at both resolution
and loading. Initially refuse all dynamic ESM imports, literal and computed
alike.
Refuse `file:`, `http:`, `https:`, `data:`, `node:` and internal extension
URLs. Bare, relative and package specifiers are aliases for captured edges
only. There is no runtime registry lookup, CWD resolution or cache fallback.

## Stdio channel

**Verified.** The spike writes UTF-8 JSON followed by LF. Its line reader
handles chunk boundaries and retains a final nonempty unterminated line.
The spike's parent answers `hello` and records a test report. The wire
contract defines a `HostCall` as `{ id, method, params }` and a
`HostReply` as `{ id, result }` or `{ id, error: { code, message } }`.
The compiler uses an 8 MiB limit on a bounded serial exchange.
[Framing](../src/channel/wire.ts#L52),
[spike parent](../src/channel/parent.ts#L51),
[wire types](../src/host.ts#L571),
[compiler message limit](../../crates/atomic-core/src/compiler_process.rs#L19),
[compiler reader](../../crates/atomic-core/src/compiler_process.rs#L92).

**Proposed.** Put the server, typed dispatcher and session state in
`crates/atomic/src/renderer_host/`, as specified in the
[Rust host design](rust-host.md#L19). Keep the pipe and process guard behind
`atomic-core`. Send a startup header and length-delimited graph on stdin
before the live channel. Give bootstrap its own size bound and deadline,
validate length, version, graph and digest, and retain the same buffered
reader when switching to NDJSON. Bootstrap is launcher input. The child's
`hello` begins the request/reply protocol.

After bootstrap, stdin carries replies and stdout carries calls. Use one
LF-terminated UTF-8 JSON value per frame, with embedded newlines escaped.
Keep the fixture's final-line behavior on EOF. Start with 8 MiB per
message, including the delimiter when present, enforced on bytes before
UTF-8 or JSON decoding and on outbound serialization. Bound in-flight and
buffered bytes separately. There is no cumulative traffic limit for a
healthy long-lived connection. An oversized reply yields a bounded
`unavailable` error with its call ID. A recovery fold must return a complete
result or an error. If ordinary bounded journal recovery needs larger
frames, agree on a protocol change before introducing paging.

The child's first call is `hello` with `protocol: 1` and its launcher-issued
`worker`. The host checks both and replies with `{ protocol: 1, host: "atomic" }`
or a protocol error. Serve other methods only after successful negotiation.
Allocate positive safe integer IDs per connection. One child receive loop
matches each reply to the promise with that ID, converts wire errors to
`HostError`, and maps `result: null` to void for void methods. IDs correlate
transport only. Durable keys and epochs still govern retries and writes.
[Hello types](../src/host.ts#L492),
[protocol version](../src/host.ts#L27),
[error codes](../src/host.ts#L538),
[host negotiation](rust-host.md#L79).

Use an async read loop and a bounded set of handler tasks. Each completion
goes through one reply writer and may arrive out of order. For `fold` with
`after` and `waitMs`, read the journal cursor, release any transaction and
wait for a wake or the deadline before reading again. Reserve admission and
reply capacity for `heartbeat` so a parked fold or saturated ordinary
handlers cannot starve it. Allow append and propose to run while the fold is
pending. Keep request ordering where the renderer or host contract requires
it, including the reference renderer's per-key commit queue.
[Fold request](../src/host.ts#L244),
[heartbeat request](../src/host.ts#L291),
[per-key commit queue](../src/renderer/host_config.ts#L20).

For an invalid call with a trustworthy, unused ID, reply `invalid`. For a
well-formed call the host cannot serve, reply `unavailable`. Close on
malformed frames with no trustworthy ID, frame size violations or a duplicate
in-flight ID. Preserve the ID reservation until its reply is written. Treat
duplicate ID fields within a JSON object as ambiguous. The child likewise
closes on an invalid or unmatched reply.
Treat EOF, a broken pipe, a process exit or failed liveness deadline as
session loss. Cancel pending transport waits and discard undeliverable
replies. Stop and reap the process, retaining bounded diagnostics. Let the
lost worker's lease and already-committed work follow journal recovery.
Transport loss does not settle the bead or undo a committed operation.
[Host transport and recovery](rust-host.md#L67).

## Tests and acceptance

**Verified.** The existing test checks React's version, a callable
reconciler, the environment shim, exact `hello` messages and refusals from
plain Deno. Its probe uses Deno APIs for stdio and error classification, and
sends a final `ChildReport` line.
[Assertions](../src/channel/channel_test.ts#L19),
[probe](../src/channel/child.ts#L17),
[hello and report](../src/channel/child.ts#L71).

**Proposed.** The first acceptance test launches the actual `atomic` binary
under the renderer profile with a captured graph of React 19.2.0,
react-reconciler 0.33.0 and scheduler 0.27.0. It exercises the scheduler
through a reconciler update, completes the exact `hello` round trip, and
shows `fetch`, `Deno` and global `require` are absent. Verify that capture
rejects a CommonJS dependency on `node:fs`. In a loader fixture that tests
the runtime independently of capture, assert the module-local
`require("node:fs")` yields the explicit resolver refusal. Probe literal
and computed imports of an existing file outside the graph and assert the
loader refusal. Include a permitted static import as a positive control.
Test the loader with an OS-readable sentinel and test the production OS
policy independently with a native fixture.

Adapt the TypeScript channel harness to select a built binary supplied by
the test runner and use the same shared wire types and framing. Drive the
production launch path through a test host with a pinned fixture graph.
Swap the Deno-specific `NotCapable` assertions for checks of absent globals,
`ReferenceError` on direct use, and explicit loader failures. Check the
expected scheduler primitives and an actual scheduled update. Have the
test entry emit a structured probe result to stderr through the renderer's
console. The harness reads it separately from `HostCall` frames on stdout.
The existing Deno harness can exercise the reference path with cached
dependencies.

Reuse the host interface tests against the Rust server where its methods
are implemented and run renderer fixtures inside the Rust child. Exercise a
long `fold` overlapped with a heartbeat and an append, and verify correlation
when replies arrive out of order. Cover invalid UTF-8, oversized frames,
duplicate IDs, child exit, a stalled reader and parent death while JS spins.
Use the crash fixture pattern to check that committed entries survive a
replacement renderer and completed work is not repeated.
[Reference journal polling](../src/renderer/journal_store.ts#L149),
[reference crash harness](../src/refhost/kill_test.ts#L61).

## Open points

| Point | Evidence | Proposed answer |
| --- | --- | --- |
| V8 flags and limits | [Core platform flags](../../third_party/deno/deno_core/runtime/setup.rs#L156), [compiler allocator and heap stop](../../crates/atomic-core/src/compiler_host.rs#L411) | Start with the linked build's standard V8 initialization. Accept no agent flags. Use per-isolate heap and backing-store limits, then tune the process budget from measured startup and steady-state footprint. Test heap exhaustion, backing-store exhaustion and a CPU spin separately. |
| Capture cost per version | [Helper graph representation](../../crates/atomic-core/src/helper_runtime.rs#L63), [renderer package pins](../deno.lock#L32) | Measure bytes for verified inputs, emitted modules, maps and bootstrap, plus cold load time and peak resident memory. Share identical blobs across versions, cap graph size and reclaim blobs only when no live or resumable version references them. |
| Stack traces | [oxc source maps](../../crates/atomic-compiler/src/typescript.rs#L83), [loader source map hooks](../../third_party/deno/deno_core/modules/loaders.rs#L209) | Compose MDX and TSX maps and serve them from captured bytes. Use logical source names and verify an exception points to the original file and column. Refuse external map fetches and keep absolute host paths out of diagnostics. |
| Startup snapshots | [Snapshot runtime option](../../third_party/deno/deno_core/runtime/jsruntime.rs#L599) | Measure re-exec to `hello` before adding snapshots. If beneficial, snapshot only the trusted, versioned prelude or fixed runtime assets. Bind the snapshot to the build and V8 pin, and initialize pipes, environment, the clock and graph after restore. |
| Missing build pieces | [Embedded build inventory](../../docs/reference/reference-build.md#L36), [TS-only transpile](../../crates/atomic-compiler/src/typescript.rs#L54), [current command profile](../../crates/atomic-core/src/codex.rs#L4365) | Add the frozen resolver and integrity capture, CommonJS adaptation and frontmatter handling. Demonstrate the narrower OS read and subprocess policy and reliable launcher supervision on each enabled platform. Use the existing V8 linkage. |

## First changes

**Proposed**, in review order.

1. Extract the persistent process guard from the existing supervision
   patterns. Exercise timeout, parent loss and reaping.
2. Add the renderer confinement profile and prove it with confined native
   probes on each enabled platform.
3. Add private renderer dispatch, bounded bootstrap and bidirectional line
   ops. Verify a `hello` exchange through the real binary with a small fixture.
4. Add the restricted prelude and scheduler primitives. Verify absent
   capabilities and timer behavior at the JS boundary.
5. Add the in-memory loader with positive static imports and explicit
   refusals. Add the CommonJS adapter with a frozen React fixture next.
6. Install render guards after trusted module preload and verify the clock
   boundary. Run the full first acceptance check against the fixture.
7. Add check-time package verification and versioned graph publication.
   Verify cold launch from a stored graph.
8. Add oxc TSX lowering with an automatic JSX runtime test. Add host MDX
   lowering after TSX works.
9. Connect the typed Rust host dispatcher and TypeScript harness. Verify
   multiplexing, failure handling and lease recovery over real pipes.
