# The Rust host for the renderer

The host is the control plane in the `atomic` binary. It owns the work graph,
journal, effect dispatch, model I/O and credentials. A separate renderer runs
the agent's component tree. It reconstructs state by folding the journal before
rendering and sends requests from the commit phase. The host validates and
authorizes each request independently of the phase the renderer says it is in.
[Host contract](../src/host.ts#L1)

**Verified** describes behavior in the current sources. **Proposed** describes
the Rust implementation and decisions still to be tested. The SQLite reference
implements negotiation, journal operations, claims, bead creation, durable
timers, signal channels with per-reader cursors and lifecycle commands. Its
dispatch table returns `unavailable` for unimplemented methods, including both
connectors and turns. Its effect module is a stub in this tree. The executable
reference behavior and the TypeScript interface together set the parity target.
[Method dispatch](../src/refhost/sqlite_host.ts#L138), [Effects](../src/refhost/effects.ts#L9), [Timers](../src/refhost/timers.ts), [Signals](../src/refhost/signals.ts), [Commands](../src/refhost/commands.ts)

## Process and channel

**Proposed.** Put the protocol, dispatch, renderer session and due-work loop in
a module at `crates/atomic/src/renderer_host/`. The binary already composes
the graph, operator CLI and runtime. Keep SQL and transactional gate/usage
primitives in `atomic-durable`, lease policy in `atomic-graph`, portable
confinement and execution through `atomic-exec::ExecutionBackend`, and Codex,
hardened Git and the child supervisor behind `atomic-core`. This keeps the
graph's dependency on durable-store types pointing in one direction and gives
the new mode the same project identity and policy as the CLI.
[Binary modules](../../crates/atomic/src/main.rs#L17), [Workspace](../../Cargo.toml#L4), [ExecutionBackend](../../crates/atomic-exec/src/lib.rs#L422)

Start the renderer only after opening the project state and resolving the
pinned renderer code and dependencies. Use a host-selected Deno executable and
a prebuilt, versioned bundle or a read-only, prefilled dependency image. For
the spike adapter, use `--cached-only`, no prompting, and at most the
`NODE_ENV` environment grant React requires. The host clears the environment
and passes an explicit allowlist. Platform confinement must also deny network,
subprocesses, file writes and private reads, including the database, other
beads' worktrees, credential stores and host/operator sockets. Agent code
receives a deterministic render environment with clock and randomness
guarded in the bootstrap. Verify that guard with hostile imports and direct
global access before treating it as enforceable.
[Renderer dependencies and environment](../README.md#L22), [React environment](../README.md#L34)

**Verified.** The compiler worker's `run_interactive` has bounded JSON-line
IPC, separate pipe readers/writer and a cleared environment. Its
`new_session` detaches the controlling terminal on Unix. The helper worker's
`process::run` applies memory and deadline supervision and kills and waits for
a child that exceeds the limit. macOS's `Supervisor::prepare` pairs with
`watch_supervisor` in a cooperating worker. Windows has a job launcher.
Linux's exec runner has a best-effort parent-death signal.
[Compiler IPC](../../crates/atomic-core/src/compiler_process.rs#L40), [Unix session](../../crates/atomic-core/src/compiler_process.rs#L483), [Helper supervision](../../crates/atomic-core/src/helper_runtime/process.rs#L142), [macOS worker lifetime](../../crates/atomic-core/src/worker_lifetime.rs#L25), [Windows job](../../crates/atomic-core/src/windows_worker.rs#L27), [Linux parent death](../../crates/atomic-exec/src/process.rs#L2104)

**Proposed.** Extract the applicable supervision primitives into a reusable
child guard. The compiler's one-call deadline and the helper's specific child
protocol need a persistent counterpart. Retain an actual child handle,
bound startup and individual calls, and on shutdown stop, kill if needed and
reap. Require a parent-loss watchdog that works for this child even if it is
stuck. The macOS helper handshake needs a trusted launcher or equivalent
because a stock Deno child lacks that handshake. Refuse launch where the
required isolation or lifetime guarantees are unavailable. The embedded
`deno_core` runs the existing compiler and captured helper workloads without
`deno_runtime`. The renderer launch needs its own executable and package
loading arrangement.
The host links the workspace's one bundled SQLite and one V8.
[Reference build](../../docs/reference/reference-build.md#v8), [Helper runtime](../../crates/atomic-core/src/helper_runtime.rs#L708)

Use private inherited pipes with one UTF-8 JSON message per line. The
bootstrap reserves its protocol writer and routes diagnostics to stderr.
The host validates frame size and structure before dispatch, bounds concurrent
calls and buffered replies, and correlates replies by `id`. A pending
long-poll must allow heartbeat and append to proceed. A successful void
reply is `result: null`. Reject a duplicate in-flight ID and close the session
if a malformed frame has no trustworthy reply ID. A broken pipe ends the session and clears pending
transport calls. Durable operations that already committed are recovered
from the database. Renderer loss stops its heartbeats and leaves its lease,
journal and already-dispatched work to normal recovery.
[Wire messages](../src/host.ts#L571)

**`hello`.** No database access. Compare the protocol version and return
`{ protocol, host: "atomic" }`, or `protocol` on version mismatch. Require
negotiation before other renderer calls. Tie the worker name to the identity
issued by the launcher and retain that identity across the session. The
reference compares the version and returns its own host name.
[Reference hello](../src/refhost/sqlite_host.ts#L294)

## Storage and transactions

**Verified.** `ProjectState::database` locates the per-project control store.
`SqliteStore::open` calls `atomic_durable::store::open_sqlite` to migrate it
and opens a connection with a 30-second busy timeout. The graph and migration
openers have no explicit WAL setting. The reference explicitly verifies WAL
and defaults to a five-second timeout.
[Project database](../../crates/atomic-core/src/state.rs#L460), [Graph open](../../crates/atomic-graph/src/sqlite.rs#L207), [Migration open](../../crates/atomic-durable/src/store.rs#L1282), [Reference pragmas](../src/refhost/sqlite_host.ts#L155)

**Proposed.** Add versioned entries to `atomic-durable::store::MIGRATIONS`
via the existing SQLite and Postgres openers. Use the same SQLite file for
the graph and host tables. Establish and verify WAL at open, enable foreign
keys on each connection, set a 5,000 ms busy timeout for this mode on
migration and serving connections, and choose `synchronous=FULL` for durable
acknowledgements. Apply the settings coherently when graph and host share the
file. WAL setup, migration, lock or commit failures surface as
`unavailable` and leave the call free of a success reply.
[Graph schema migration](../../crates/atomic-durable/src/store.rs#L250), [Postgres opener](../../crates/atomic-durable/src/store.rs#L1318), [SQLite migration transaction](../../crates/atomic-durable/src/store.rs#L1634)

Proposed tables and constraints, with an `atomic_renderer_` prefix for new
tables:

| Table | Contents and indexes |
| --- | --- |
| `journals` | Journal ID, unique graph item FK, effect declarations, verified subject, pinned code version, budget reference and terminal JSON. Create a host-owned graph item also for a standalone root so lease checks have a single authority. |
| `entries` | Database-assigned increasing seq, journal, canonical key, kind, JSON payload, epoch and optional answer seq. Index `(journal, seq)`. Partial uniqueness for `(journal, kind, key)` on read, settle, error and admission, and `(journal, answers)` on delivery. Require the answer to belong to the journal. |
| `snapshots` | One row per journal with covered seq and folded JSON state. Keep the journal entries available to incremental readers and delivery checks. |
| `effects`, `effect_intents` | Unique logical request `(journal, key)` and operation ID, frozen descriptor, stage, gate/provenance, hold deadline, dispatcher ownership and outcome. One charged intent per operation. Index tool and scope for counts, and tool, verified subject and intent time for the sliding window. |
| `gate_links`, `outcomes` | Bind existing gate IDs to journal and request key, deadline and exact approval tuple. Keep unique outcome IDs and journal sequence links. Reuse the gate decision and credential tables. |
| `timers` | Unique `(journal, key)`, original duration, absolute due time and fired entry. Index due rows. |
| `messages`, `subscriptions` | Ordered messages per channel, authenticated sender and ingress identity. Per-scope subscription with fixed channel and last consumed cursor. Index subscriptions by channel. |
| `commands`, `scope_state`, `mutexes` | Idempotent command records with output seq, effective scope state and unique named mutexes with owning scope and full lease identity. |
| `turns`, `turn_attempts`, `codex_configs` | Unique logical turn key, frozen input and base checkpoint, execution attempts and durable candidates, terminal entry and immutable effective config. Reference existing usage reservations by request and attempt. |

Use regular JSON text and checked decoding. SQLite can allocate sequences
with an integer primary key and `AUTOINCREMENT`, as the reference does.
Persist the graph lease fields in their existing tables. An epoch on a
journal entry records history and carries no authority by itself.
[Reference tables and indexes](../src/refhost/sqlite_host.ts#L159), [Existing lease and acquisition tables](../../crates/atomic-durable/src/store.rs#L250)

Reuse the short `Tx`/control-transaction pattern in `atomic-durable`. Expose
a host store constructor or transaction entry point independent of workflow
execution. Extract in-transaction graph operations that take that same
`Tx`. Current standalone graph methods own their transaction and can't be
nested for this purpose. On SQLite, take `BEGIN IMMEDIATE`, load the journal
and graph item, check the session's full lease against the current lease row,
and write the journal and related state through that transaction. Verify
before treating a duplicate as success. For host-owned completion, lock and
read the current graph item to stamp the entry epoch and check the durable
work record that authorizes the completion.
[Graph transaction wrapper](../../crates/atomic-graph/src/sqlite.rs#L682), [Control transaction API](../../crates/atomic-durable/src/runtime.rs#L665), [Backend transaction implementation](../../crates/atomic-durable/src/runtime.rs#L1195), [Lease validation](../../crates/atomic-graph/src/transactional_claim.rs#L529), [Host entry epoch](../src/refhost/sqlite_host.ts#L269)

Postgres should lock the journal's authoritative graph item and lease in a
consistent order. Serialize cap admission across journals by locking a cap
bucket for the relevant subject/tool or by using serializable transactions
with retries. Use a journal-local order allocator under the journal lock so a
later fold cannot skip an earlier allocated but later committed write. Read
each fold in a consistent snapshot. SQLite polling and Postgres
`LISTEN/NOTIFY` are wake-ups over persisted deadlines and cursors. Never hold
a transaction across a wait, sandbox run, provider call, Git operation or
outbound send. Use the durable runtime for fixed-order host jobs such as
trigger intake, schedule dispatch and cleanup. Bead recovery follows
claim, fold and render. Workflow waits use positional
checkpoints, so timers and signals have their own host tables.
[Workflow receive](../../crates/atomic-durable/src/runtime.rs#L571)

## Journal

### `append`

In one fenced write transaction validate the nonempty batch, each key and kind,
and the `answers` rule. Insert in supplied order. Only the renderer kinds are
accepted. A delivery must reference an existing seq in this journal, including
an eligible entry inserted earlier in the batch. An invalid entry rolls back
the entire batch. For `read`, `settle`, `error` and `admission` return
the first row for the kind and key. For `delivery`, return the first row
for the answered seq. State always gets a new row. Duplicate replies include
the recorded payload even when it differs. The Rust append path and key codec
are new. Use the graph fence and the durable publisher's pattern of checking
the fence before deduplication.
[Reference append](../src/refhost/sqlite_host.ts#L334), [Key codec](../src/keys.ts#L54), [Publication fence](../../crates/atomic-durable/src/publication.rs#L782)

The renderer stages callback state writes as one `DeliveryPayload.sets`
list. A committed delivery is applied on replay. An unanswered result can
rerun its callback. Callback code must confine durable changes to this batch
and later keyed requests.

### `fold`

Run due host work in its own short transactions and wake dispatchers
without waiting for their sends. Read journal epoch, head,
snapshot and ordered entries in one read transaction. Omitted `after`
returns the latest stored snapshot and its suffix. A supplied `after`
returns only later entries and omits the snapshot. An unclaimed journal
reports epoch zero. An empty journal reports head zero. Closed journals
remain readable. End each read before waiting. A monotonic deadline bounds
the poll, and timed rechecks catch commits from other processes. The initial
polling implementation can use the reference's up-to-25-ms cadence. This is
a new read path over the durable store's read transaction helper.
[Reference fold](../src/refhost/sqlite_host.ts#L388), [Read transaction API](../../crates/atomic-durable/src/runtime.rs#L673)

### `snapshot`

In the write transaction verify caller authority and bound `upTo` by zero
and the journal head. Upsert the snapshot as supplied. Protocol 1's reference
allows replacement with a lower valid seq, so keep the ledger and document
that a snapshot is the most recently stored checkpoint. A monotonic
compaction watermark, or deletion of entries, needs its own contract.
[Reference snapshot](../src/refhost/sqlite_host.ts#L414)

## Claims

### `claim`

In one write transaction read the graph item, lease, blocker/due state and
pinned code version. Report `closed` for terminal work, `busy` with actual
holder and deadline while the lease is live, including the same worker, and
otherwise acquire eligible work. Advance the epoch by exactly one on a
successful host acquisition and allocate the internal acquisition identity.
Return the expiry from the row written. An unknown journal is `not-found`.
After reclaim, fold the same journal.

**Verified.** `transactional_claim::claim` is the reusable transaction shape.
Its acquisition replay returns the original lease and takeover can advance
the epoch by two. `SqliteStore::claim` uses `claim_id`, whose same-claimant
fast path renews the lease. Extract a renderer-specific admission policy over
the shared lease operations for the reference semantics. Keep the legacy
graph acquisition rules for their own callers. Workers need a ready-plus-held
view with version eligibility checked again in the acquisition transaction.
[Transactional claim](../../crates/atomic-graph/src/transactional_claim.rs#L799), [SQLite claim_id](../../crates/atomic-graph/src/sqlite.rs#L1989), [Ready items](../../crates/atomic-graph/src/sqlite.rs#L972), [Reference claim](../src/refhost/sqlite_host.ts#L310)

### `heartbeat`

Update the deadline in a short write transaction that checks the session,
epoch, claimant and acquisition. Protocol 1 uses exactly `now + ttlMs`,
including reductions. An expired lease remains renewable until it is replaced
or revoked. A reclaim and a competing heartbeat serialize on the lease row.
The graph's ordinary heartbeat updates the expiry. The transactional
`renew` instead keeps the greater of the current and proposed deadlines.
Extract a checked variant that returns the deadline. Coordinate the graph's
expiry sweeps with renderer-hosted items.
[SQLite heartbeat](../../crates/atomic-graph/src/sqlite.rs#L1567), [Transactional renew](../../crates/atomic-graph/src/transactional_claim.rs#L553), [Reference lapsed heartbeat test](../src/refhost/sqlite_host_test.ts#L315)

### `close`

In a fenced write transaction save the terminal JSON result, transition the
item with `done` as success or `failed` as failure, and release the lease.
Make blockers see the same graph transition. A retry with the same recorded
lease, status and result returns the original success. A different terminal
result is `invalid` for that lease. A superseded caller gets `stale-epoch`.
Use the terminal-proof checks in `SqliteStore::finish` and
`transactional_claim::close_with_commit` where required. Source any commit
proof from the host's recorded turn and configured branch evidence. Extract a
finish-in-transaction helper and record the terminal result with it.
[Graph finish](../../crates/atomic-graph/src/sqlite.rs#L1591), [Branch-proof close](../../crates/atomic-graph/src/transactional_claim.rs#L1077), [Reference close](../src/refhost/sqlite_host.ts#L424)

## `read` connectors

**Proposed.** In a short read transaction resolve the journal, access rights
and permitted resources for the renderer session. Perform the connector
outside that transaction. A workspace selection is a resource name resolved
by the host. Use the authorized attempt's directory or a pinned read view
with its lifetime held open for the call. The host writes no entry. The renderer records the value or boundary error via `append`.
[Read request and result](../src/host.ts#L318)

| Connector | Sandbox and existing code | New behavior |
| --- | --- | --- |
| `files` | Use host-owned directory handles and a no-follow walk confined to the permitted worktree. Model the open on the descriptor-relative regular-file read in `config::read_selected_profile`. [File opening](../../crates/atomic-core/src/config.rs#L265) | Read bounded UTF-8 in the requested order, with `null` only for a missing path inside the allowed tree. Reject symlinks, special files, escapes, unreadable paths and unknown worktrees. |
| `shell` | Run argv through `ExecutionBackend::run` with the worktree read-only, no writable project mount or network, and private state, home and sibling paths denied. Use a confined backend backed by `ExecSandbox::confine` and a blocking task. [Command limits and mounts](../../crates/atomic-exec/src/lib.rs#L123), [Confinement](../../crates/atomic-core/src/codex.rs#L4599) | Require a verified backend and host-selected executable resolution. Set time, output and resource bounds. Return nonzero exit and stdout/stderr as data. Signal, limit and sandbox errors become `read-failed`. |
| `query` | New connector over a configured read-only role, or a read-only SQLite connection to an explicitly authorized data file. Reuse the bound-parameter pattern in `Tx::query` helpers. The control DB is private. [Typed SQL adapter](../../crates/atomic-durable/src/runtime.rs#L446) | Map name to configured statement and validate parameters. Use a short read-only query transaction with a deadline and row/byte limits. Refuse unknown names and disallow execution privileges for functions that can write. |
| `http` | Extract bounded reads and client construction from `http_tools`. Require a host egress policy that checks the resolved destination and rejects private or unapproved addresses. Disable redirects and ambient proxy, cookies and credentials. [HTTP client](../../crates/atomic-core/src/http_tools.rs#L706), [Body bound](../../crates/atomic-core/src/http_tools.rs#L898) | Only GET/HEAD, no request body. Allowlist headers, cap time/body, redact sensitive response headers, and return explicit HTTP status and body. Define stable handling of repeated headers and non-UTF-8. |
| `named` | Use a fixed registry with typed arguments and explicit resource permissions. For recorded commits, build `git.diff` on `Repo::review_diff` and `git.treeHash` on `Repo::tree_of`. [Diff](../../crates/atomic-core/src/git.rs#L1138), [Tree](../../crates/atomic-core/src/git.rs#L1096) | Accept scoped commit references resolved by the host. Keep the Git wrapper's no-driver checks and reject arbitrary command arguments. A hash of live files would need a separate read-only implementation since writing a Git index is a mutation. |

## Requests

### `propose`

In the fenced write transaction look up the canonical request key. Compare
the tool, binding and canonical input hash. A matching repeat returns its
current stage, operation ID and optional gate. A mismatch returns
`conflict`. Store approval directives with the first request and treat
changed approval directives as a conflict under a clarified protocol.
Allocate one operation ID from the logical request, independent of payload,
epoch and dispatch retries. Append `proposal` in the same transaction
and persist the policy result or any gate opened by policy.

Check tool declaration and trusted binding, and reject malformed input
against the tool schema. A policy error or absent verdict requires approval.
`approval: "always"` opens a new gate. A cited `approvedBy` must resolve to
a properly scoped explicit human approval of the same tool, binding and input.
A typed answer alone carries no dispatch authority. An effect refused by
policy, binding or caps records a refused outcome so fold can settle it.

Extract stable identity and approval binding patterns from `DeliveryPlan::key`
and `admit_checked`. The existing table handles a specific delivery plan and
its slots. Build a generic ledger and adapter registry. For command effects
the adapter invokes `ExecutionBackend` and treats a lost runner as an
ambiguous send.
[Delivery identity](../../crates/atomic-durable/src/delivery_effect.rs#L85), [Intent admission](../../crates/atomic-durable/src/delivery_effect.rs#L434), [Lost runner classification](../../crates/atomic-exec/src/lib.rs#L412)

The host dispatcher first commits an intent in a short fenced transaction.
Check scope state, the lease, exact approval and the bead, scope and subject-window
limits together with inserting the charged intent. Recheck after a gate,
and charge each operation once. Use the usage ledger's atomic admission
pattern for counts and any policy totals. Before sending, take a second
short transaction to recheck the epoch and hold/cancel state and claim the
dispatch slot. Once this transaction commits, the send may have happened.
The host sends outside the transaction. Commit matching receipt, terminal
stage and `outcome` entry together, once, even if a reclaim has occurred.
[Usage admission](../../crates/atomic-durable/src/usage.rs#L499), [Existing receipt recording](../../crates/atomic-durable/src/delivery_effect.rs#L808)

On reclaim, adopt an intent with no dispatch claim under the successor's
epoch after checking scope and hold state. A committed dispatch claim with
no result needs same-ID provider deduplication or reconciliation.
A positive match can resolve the intent. A miss or unreadable target leaves
it unresolved. A non-deduplicated resend needs verified evidence that the
prior dispatcher is drained and the old send cannot still land, plus adequate
evidence about its effect. Otherwise park the scope as `unknown`, and use a
credentialed resolution with a recorded receipt or explicit release policy.
For a Git effect add a host-authored operation trailer and read the bound ref
for the exact match with the hardened Git wrapper. Keep the in-flight
dispatcher identity distinct from the renderer lease.
[Operation lookup](../../crates/atomic-durable/src/delivery_effect.rs#L344), [Git commit plumbing](../../crates/atomic-core/src/git.rs#L1162), [Credentialed park release](../../crates/atomic-durable/src/release.rs#L273)

### `hold`

In one fenced transaction find the effect by key and record its desired
pre-dispatch hold state. Retain the underlying stage and any charged intent
so release cannot count or gate it twice. Preserve the first hold deadline
while held. On a true-to-false transition wake dispatch. Serialize hold
against the transaction that takes the dispatch slot. Existing sends and
terminal results keep their stage. A due sweep atomically withdraws overdue
holds and appends the outcome. This transition and deadline are new. The
host owns the interval, defaulting to one day as specified by the reference option.
Unmount alone releases no claim, mutex or worktree.
[Hold contract](../src/host.ts#L376), [Hold option](../src/refhost/context.ts#L48)

### `ask`

In a fenced write transaction deduplicate by key and compare the recorded
question, addressee, timeout duration and `about`. Return the existing gate
or a conflict for changed terms. On first use, resolve authorized approvers,
freeze the question and optional effect tuple, set the absolute deadline
once and append `ask` with the gate insert. A due sweep and `answer` resolve
the same gate in competing write transactions. Expiry writes a `timeout`
outcome. Reuse `gate_id`, question validation, approver resolution and
`expire` through extracted transaction helpers. The existing `gate` workflow
uses a run and step plus a positional receive. Use journal and request-key
identity and wake folds on commit. Extend gate ownership and projection to
recognize a journal owner, so existing run lookups and gate redelivery do not
expect a workflow for it.
[Gate identity](../../crates/atomic-durable/src/gate.rs#L399), [Question validator](../../crates/atomic-durable/src/gate.rs#L148), [Approver resolution](../../crates/atomic-durable/src/gate/approvers.rs#L109), [Gate expiry](../../crates/atomic-durable/src/gate.rs#L666), [Workflow gate](../../crates/atomic-durable/src/gate.rs#L757)

### `setTimer`

Insert the keyed timer and fixed `fireAt` in one fenced write transaction.
A repeat returns the first deadline and `existing`.
A due-work transaction locks the timer, verifies it is still pending, marks
it fired and appends one `timer` entry under the current epoch. The timer
schema, due query and poll wake-ups are new. Use the gate's persisted
deadline/conditional expiry pattern. Host wall time determines due dates
across restarts, while the fold timeout uses monotonic time.
[Timer contract](../src/host.ts#L404), [Gate expiry transaction](../../crates/atomic-durable/src/gate.rs#L666)

### `readSignals`

In a fenced write transaction create or find the subscription by journal and
key, verify the fixed channel and authorize the reader. Read committed
messages after its cursor and write one `signal` entry and the new cursor
together. Return its entry or `null`. A background scan and `post` use the
same transition for later messages. Use the durable store's read/write
transaction pattern. The message tables, per-channel sequence, enrollment
and cursor updates are new. Define a new subscription to start at zero and
retain its cursor across reclaims.
[Signal register contract](../src/host.ts#L418), [Control transactions](../../crates/atomic-durable/src/runtime.rs#L1155)

### Renderer `command`

In a fenced write transaction accept rendered cancel on authorized scope
targets, recording `from: "renderer"`. Persist command identity, the entry,
the scope state and any changes to requests or mutex ownership atomically.
Cancel stops new work, withdraws undispatched requests, releases mutexes
owned by the cancelled scope or its descendants under the matching lease,
and schedules interruption of live turns after commit. The host re-drives
pending interruptions after restart. Pause/resume, withdrawal and release
require the dedicated operator or authorized policy path. Use the graph's
transaction-safe release pattern in the new command state machine.
[Command wire shape](../src/host.ts#L436), [In-transaction lease release](../../crates/atomic-graph/src/transactional_claim.rs#L721)

## Operator methods

Serve these through an authenticated CLI or a separately authorized
administrative connection. Never route them through renderer method
dispatch. Resolve principal and project before accepting the payload and
verify mutable enrollment or policy inside the write transaction. Reuse
the CLI's `operator_credential`, gate verification and the protected
credential platform check. Derive the persisted `from` and `by` from
verified identity. The test harness uses a test-only credential or
trusted ingress identity on a separate channel.
[Operator interface](../src/host.ts#L628), [CLI credential](../../crates/atomic/src/gates.rs#L239), [Credential verifier](../../crates/atomic-durable/src/gate/credential.rs#L134), [Credential platform check](../../crates/atomic-core/src/credential.rs#L86)

- **`createBead`.** In one write transaction create the authorized graph item
  and its journal and budget, validating declarations and storing the code
  version and verified trigger subject. Extract the graph `create_item`
  insertion and request fingerprint to work under the caller's transaction.
  The current reference reports `invalid` on a duplicate journal. A trigger
  can replay through its own stable ingress request before invoking creation.
  [Graph creation](../../crates/atomic-graph/src/sqlite.rs#L1211), [Reference creation](../src/refhost/sqlite_host.ts#L301)
- **`answer`.** In one write transaction load gate and linked request,
  verify project, approver, unchanged proposal and deadline, and validate
  the typed answer. First resolution wins. A repeat of the same authenticated
  command returns success and reuses the outcome. Competing decisions fail.
  Record gate resolution, outcome ID, exact approval binding when applicable,
  and `outcome` entry together. A wake-up follows commit. Refactor
  `gate::decide` so its in-transaction decision logic can append the entry.
  [Gate decision](../../crates/atomic-durable/src/gate.rs#L972), [Answer validation](../../crates/atomic-durable/src/gate.rs#L1142)
- **`post`.** In one write transaction verify the channel's permitted sender,
  insert one ordered message under a stable ingress ID and append messages
  for active subscriptions, advancing their cursors atomically. For bounded
  fan-out, persist delivery work with the message and let each cursor
  transaction catch up. Reject a changed payload under an existing ingress
  ID. For the new store, reuse the durable runtime's separation of a
  persisted record and a keyed wake-up.
  [Signal sender contract](../src/host.ts#L603), [Keyed runtime send](../../crates/atomic-durable/src/runtime.rs#L651)
- **Operator `command`.** Under a write transaction lock the target journal
  and current graph authority, authenticate the operator and record the
  same lifecycle transition and entry as above. Resume unpauses the scope.
  Release names a hold, park, mutex or claim and verifies the target identity. Withdrawal resolves requests that can still be prevented
  from dispatch. Pausing preserves current resources and in-flight work.
  Reuse the credentialed release pattern and graph lease checks.
  [Operator command shape](../src/host.ts#L610), [Park release](../../crates/atomic-durable/src/release.rs#L273)
- **`ledger`.** In a project-scoped read transaction return the journal's
  effects in stable proposal order as `LedgerRow[]`. Report a missing
  journal explicitly and avoid exposing inputs or credential material.
  Build a generic projection from the delivery lookup pattern, which works
  by plan and slot.
  [Ledger shape](../src/host.ts#L619), [Delivery row lookup](../../crates/atomic-durable/src/delivery_effect.rs#L344)

## Codex `turn`

**Verified.** The control-plane `atomic_core::runtime::run_turn` opens
a backend workspace and starts a fresh thread, returning only the final
answer. `HostedThread::start_turn` submits `turn/start` and returns the
opaque turn ID. `Hosted::start` currently selects an in-memory thread
store. `AtomHost::thread_config` consumes a host-supplied pending config
for a new thread, while `thread_reload_refused` refuses forks and reloads.
The pinned Codex protocol supports an inclusive `thread/fork` with
`lastTurnId` and returns a fresh thread. The normal fork handler uses its
own configuration path, and the experimental live-parent mode cannot be
combined with that cutoff. The pinned core also exposes
`ThreadManager::fork_legacy_thread` and `fork_prepared_thread` for
host-supplied start options. Codex can emit a terminal event before a
successful durable flush. These pin behaviors were checked in the dependency
source named by the workspace manifest.
[Turn contract](../src/host.ts#L465), [Runtime turn](../../crates/atomic-core/src/runtime.rs#L1287), [Turn submission](../../crates/atomic-core/src/codex/app_server.rs#L1681), [Thread config](../../crates/atomic-core/src/codex/app_server.rs#L891), [Fork refusal](../../crates/atomic-core/src/codex/app_server.rs#L925), [Current thread store](../../crates/atomic-core/src/codex/app_server.rs#L1167), [Codex pin](../../Cargo.toml#L96)

**Proposed.** Add a private persistent session path in `atomic-core`, with
the host in charge of the actual fork options and a per-bead Codex home and
rollout lineage outside the sandbox. Use configured provider access without
copying the operator's personal credential store. Retain checkpoint ancestry
while a journal can recover. Keep the existing app-server fork refusal and
give the new path an explicit trusted fork entry. Select the persistent
store when starting the managed server, and keep that server out of stock
client socket discovery. Bind its control transport to the current graph
claim, including attachment, settings, and approval and tool replies.
Reuse the existing graph fence before publication and in asynchronous
host work that changes durable state. Prove that recovery applies the same
sandbox and workspace placement as creation. The host freezes effective
instructions, model, provider and environment/network policy for every
attempt. Empty `allowHosts` means network off for the turn's tools. Use
the existing profile-building checks and refuse unsupported isolation.
[Hosted configuration](../../crates/atomic-core/src/codex/app_server.rs#L409), [Turn configuration](../../crates/atomic-core/src/codex.rs#L5876)

1. **Admission.** Inside a short fenced write transaction verify the scope,
   fixed agent spec, turn number and exact `after` tuple against the latest
   completed turn in this scope. Use the host-recorded initial base for turn
   one. The renderer replays the token reservation recorded with the input.
   Compare any existing logical turn for input, predecessor, spec and
   reservation conflicts. A running or published exact match returns
   `existing`. Freeze the selected base and config and create the new attempt
   with its budget reservation. Return `parked` and record the reason if the bead cap prevents
   admission. Extract the `usage::admit_in` transaction logic to couple it to
   the attempt record because `Ledger::admit` owns its transactions.
   [Budget admission](../../crates/atomic-durable/src/usage.rs#L1116)
2. **Prepare and run.** Outside SQL, reset a host-owned attempt checkout to
   the recorded commit with `Worktrees::prepare`, which removes and recreates
   a detached worktree at a full commit ID. Derive its path from the
   admitted claim epoch and attempt so a former holder can only reach its
   own checkout. Reopen the private store and fork through
   the recorded completed turn. The private path can prepare the stored
   fork boundary and pass it with host-built `StartThreadOptions` to
   `fork_prepared_thread`. For turn one or its retry, start a fresh thread at the saved base with the saved instructions. Submit only the
   input for this turn. Confirm the terminal thread/turn ID and durable
   transcript boundary before publishing a completed checkpoint. A
   missing boundary fails the attempt. Use the frozen prefix when
   reconciling a lost first `turn/start` reply, and match completion to the
   actual turn ID. Reuse the existing event loop and progress meter. Seed
   the meter from the fork's inherited counters so publication charges
   only the recovered attempt's delta. Retain charges reported before a
   crash, including before retry on reclaim.
   [Worktree reset](../../crates/atomic-core/src/worktree.rs#L420), [Meter progress](../../crates/atomic-core/src/codex.rs#L6585), [Turn loop](../../crates/atomic-core/src/codex.rs#L6670)
3. **Commit and publish.** Make the commit outside the sandbox with
   `Worktrees::commit`. Keep it under an attempt ref and persist a private
   candidate tied to the attempt, base and durable transcript boundary.
   In a short transaction recheck the lease and attempt, then settle usage
   and append the `turn` entry with output, usage and the two commit IDs.
   Reuse the candidate/publication fence pattern. Let the current holder
   adopt a complete candidate on restart after verifying it belongs to the exact logical turn
   and before admitting a new model attempt. A crash before a
   candidate can be proven may repeat that turn, starting from the previous
   published checkpoint. An orphan Git ref or transcript alone grants no
   authority. A stale completion may settle its own charge but may not
   publish the winning turn. Record crash interruptions on the attempt.
   An explicit cancellation can report `interrupted` as a terminal entry.
   [Worktree commit](../../crates/atomic-core/src/worktree.rs#L570), [Publish in transaction](../../crates/atomic-durable/src/publication.rs#L711), [Usage interruption](../../crates/atomic-durable/src/usage.rs#L1189)

## Compatibility decisions still open

The proposed resolutions below need matching contract tests. A change to wire
shape belongs behind a new `HOST_PROTOCOL` and an explicit negotiation check.
[Protocol version](../src/host.ts#L28), [Error codes](../src/host.ts#L538)

| Verified gap | Proposed resolution |
| --- | --- |
| JavaScript uses numbers for epochs, sequences, message cursors, IDs, times and counters, while Rust graph/session and SQL storage use 64-bit integers. Reference TTL arithmetic accepts finite fractional deadlines. Some other fields already require safe integers. | Use checked integral milliseconds and safe nonnegative integers for protocol counters, through `2^53 - 1`. Check inputs, deadline additions and allocations before committing. Refuse bad input as `invalid` and storage exhaustion as `unavailable`. If the range needs to grow, negotiate decimal strings in a later protocol. |
| The TS key codec counts UTF-16 units, escapes reserved characters and distinguishes omitted attempt from zero. JS can also represent unpaired surrogates. Generic JSON values are JS numbers and optional fields must be omitted. | Port the grammar, segment comparisons and canonical vectors. Reject unpaired surrogates at the wire boundary and preserve string contents and null where specified. Use one explicitly specified cross-language canonical JSON encoding for fingerprints, with vectors for object order, Unicode, number spelling and negative zero. The current gate digest's canonicalizer is a starting point. [Key validation](../src/keys.ts#L15), [Gate canonicalization](../../crates/atomic-durable/src/gate.rs#L481) |
| Graph absence, fencing, close-policy refusal and store failures use Rust-specific errors. `ClaimResult` has no blocked/not-ready or version-ineligible result. | Map missing resources to `not-found`, superseded leases to `stale-epoch`, bad arguments to `invalid`, connector failures to `read-failed` and temporary service/storage failures to `unavailable`. Use `unavailable` with a specific reason for blocked/version-ineligible claims until the protocol adds a result. Keep claim busy, effect refusal and declared conflict results as data. |
| Reference core checks epoch equality alone in `heartbeat`, `snapshot` and `close`. It permits some epoch-zero writes and some writes after close, and repeat close can overwrite the result. Graph leases carry claimant, session and acquisition provenance. | Require a real session-bound lease for renderer writes and reject closed journals, with the exact terminal replay exception above. Tighten the reference where it permits unauthorized mutation. Keep the tested expiry behavior and use the internal acquisition identity to fence stale work. [Reference epoch checks](../src/refhost/sqlite_host.ts#L227), [Reference close](../src/refhost/sqlite_host.ts#L424) |
| Claim, state append and several operator methods lack retry keys. Timer replay promises the first deadline but has no conflict result. | Treat a repeat protocol-1 claim against a live lease as busy, including after a lost reply. Reconnect and reclaim after expiry. For state append, end the session on an ambiguous reply and fold before continuing, with no blind transport retry. Add explicit IDs where callers need cross-session replay. Derive an answer replay key from gate and authenticated decision until an explicit command ID exists. Keep timer replay at its first deadline and specify conflicting durations before changing that behavior. |
| Questions are opaque, and operator requests lack command IDs, display proposal digests or credential fields. Existing local approver resolution selects its enrolled operator. | Keep credentials off renderer IPC. Define typed question and explicit approval schema, check `to` against deployment policy, and have the CLI submit the digest it displayed. Server authentication and role binding need a separate deployment implementation. The operator API also needs gate list/detail and park resolution to back the CLI. |
| Effect wire stages do not include `checked`, `declined` or `timeout`. The tool contract exposes a deduplication flag and an optional reconciliation read, with no evidence of deduplication lifetime or dispatch drain. | Store check result, approval and specific terminal reason internally. Project gate decline/timeout as terminal refusal in the ledger and preserve the distinct journal statuses. Require trusted tool metadata for deduplication and drain, and document how an `unknown` outcome is amended or released before exposing that operation. |
| A scope key identifies a command target but cannot distinguish repeated pause/resume cycles or specify the resource expected by release. Signals lack operator ingress identity. The interface also has no named mutex acquire or ready-plus-held view. | Deduplicate a rendered cancel by scope and attempt. Use a CLI command ID and expected scope or lease identity on the trusted operator boundary, and an ingress ID for posts. Add versioned capabilities for renderer work discovery and named mutex acquisition before exposing them. |
| `turn.after` contains three identifiers, and `TurnPayload` combines completed and non-completed states without a configuration reference. The wire reservation is a single number and existing meters charge across richer allowances. | Resolve the exact predecessor tuple to an immutable config in the host for protocol 1. Consider a versioned `codexConfigId` and a discriminated checkpoint type. Count `reserveTokens` as a request subject to host limits, and derive a conservative reservation and settle measured use with existing allowances. Define omitted reservation and cancellation semantics before enabling real turns. |

## Conformance and crash tests

Parameterize the TypeScript reference test fixture by a `Host` and an
`Operator`. Run the same contract cases against the in-process reference
and a Rust test entry that serves the production renderer dispatch over
JSON lines. A TypeScript proxy reconstructs `HostError` and converts a
void result to `undefined`. Put test clock, authenticated operator fixtures,
fake tools and failpoint barriers on a separate test-only channel. Split
reference-only assertions such as host name, raw SQLite contention setup
and missing module behavior from the shared cases. Retain exact results and
error assertions for shared cases. Exercise connectors and feature modules
as a common implementation becomes available. Keep the same SQLite
contention test against the Rust store, asserting rollback and a subsequent
success. Use `keys_test.ts` vectors on both sides of the channel.
[Test fixture](../src/refhost/sqlite_host_test.ts#L22), [Cross-process worker](../src/refhost/testing/worker.ts#L7)

Use the named self-kill helpers and failpoint inventory and the Rust
`crash::child` / `kill_and_recover` baseline driver. For a renderer-only
kill, stop it at a deterministic barrier, kill and reap the actual child
handle, check its signal and confirm the host still serves. For host kills,
check that the renderer exits as well. Reuse the seeded random-kill loop
with both process roles and compare the drained final fold/tree and send
counts with an uninterrupted run.
[Core failpoint](../../crates/atomic-core/src/failpoint.rs#L21), [Durable failpoint](../../crates/atomic-durable/src/failpoints.rs#L245), [Inventory check](../../crates/atomic/tests/failpoints.rs#L400), [Child harness](../../crates/atomic/tests/crash.rs#L681), [Recovery driver](../../crates/atomic/tests/crash.rs#L912), [Seeded kill loop](../../crates/atomic-durable/tests/kill_spike.rs#L63)

- Kill after claim commit and before first append. Reclaim from a second
  host, then prove a delayed old append refuses. Test a third connection
  competing for work and the last subject cap slot. [Claim recovery](../../crates/atomic/tests/graph_claim.rs#L1198)
- Kill after effect intent and after dispatch before outcome. Assert one
  operation ID and the expected receipt, same-ID retry or park. Kill after
  an ask opens and race answer with expiry and credential revocation.
  [Delivery recovery](../../crates/atomic/tests/delivery_recovery.rs#L346), [Gate recovery](../../crates/atomic-durable/tests/gates.rs#L224)
- Kill between result and callback delivery, and again after delivery commits.
  Assert that an unanswered result can run its callback and a recorded
  delivery reapplies the sets once. Exercise lost replies and stale epochs.
- Kill mid-Codex turn after usage progress and partial file and transcript
  changes. Reopen the store, fork at the prior completed turn and verify the
  new request has the original instructions and prior history, with neither
  partial transcript nor tracked or untracked edits. Assert retained charges,
  no repeated completed turn, and refusal to publish from the stale attempt.
  [Mid-turn usage recovery](../../crates/atomic/tests/budgets.rs#L2042)
- Attempt operator calls from the production renderer, shell connector and
  model sandbox. Check specific refusals and absence of mutations using
  enrolled credentials that succeed on the operator path.
  [Shell self-approval test](../../crates/atomic/tests/self_approval.rs#L418)

## First Rust changes

1. Port wire DTOs, errors and key/number conformance vectors. Add a bounded
   JSON-line adapter with `hello` and a shared test fixture.
2. Add SQLite journal migrations and shared connection settings. Extract the
   short host transaction API, then add graph creation and the fenced claims.
3. Add append, fold and snapshot, with sub-process reclaim, stale-writer and
   delivery tests before exposing renderer sessions.
4. Extract child supervision and add the confined renderer launch. Exercise
   shutdown, backpressure and separate renderer/host kills.
5. Add the read registry and each connector with its own confinement tests.
6. Add timer firing and then signal cursors, each with restart tests.
7. Extract gate transactions and add authenticated asks and answers.
8. Add effect proposals and cap admission. Follow with dispatch and
   reconciliation against a durable fake sink.
9. Add recorded lifecycle transitions and test command ordering against
   a competing dispatch, claim release or mutex acquisition.
10. Add the private persisted Codex start/fork adapter and cutoff test.
    Connect worktree reset, metered attempts and fenced publication to `turn`.
11. Add the mixed-workload crash suite, then port the storage suite to
    Postgres with explicit locking and concurrent allocation checks.
