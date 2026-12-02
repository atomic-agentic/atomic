# Availability and delivery stages

Atomic v0.1.0 established the first release. This page describes capabilities
by stage and identifies later plans where they appear. Built CLI behavior is
exercised by repository tests; the [release page](https://github.com/atomic-agentic/atomic/releases)
shows which versions and artifacts are currently published.

The first-release path and the full interactive CLI arrive at different stages.
The documentation leads with the complete product picture so readers can see why
the coding agent and framework belong together.

| Stage | Target experience |
| --- | --- |
| **v0.1 · one developer** | `init`, `run`, `runs resume`, local headless `serve`, `check`, evals and run inspection; file-defined Codex/lite/exec atoms; sequential durable workflows; local gates; local artifacts, budgets and basic spans |
| **v0.2 · local graph and authoring** | SQLite work graph with Beads import/export and graph-driven work; Astro authoring with Boa helpers; coding review and delivery gates |
| **v0.3 · one V8 and the local console** | The Astro compiler and helpers on `deno_core` over Codex's V8; Codex's terminal client and `atomic exec`; the [local web console](../guides/local-console.md) for runs, decisions, the work graph and goals |
| **v0.4 · React console** | The local console renders its shell through embedded Deno and hydrates using ES modules served by the binary |
| **v0.5 · a team** | Full interactive CLI attachment, live agent supervision, shared Postgres graph and messages, initial identity/audit controls, full OpenTelemetry integration and optional local trace helper, Slack approvals, OpenAPI tools, triggers, parallel composition and merge queue |
| **v0.7 · models and data** | Planner and code context, broader model routing, TypeScript in atoms on Deno, application data sources, typed files, retrieval, multimodal work and outcome-based learning |
| **v1.0 · platform** | Remote workers/environments, Kubernetes/Substrate execution, extended TUI panes, TypeScript workflows, published MCP workflows, A2A, broader enterprise controls and the web console for teams and fleets |

Codex's native web search and MCP client already exist upstream; Atomic
configuration and policy integration remain planned; native web search does not
depend on the later RAG milestone. Slack MCP access, inbound Slack triggers and
Slack gate approvals are separate integrations, with Atomic adapters still planned.

The first authoring skill, `atomic-create-atom`, is installed today by
`atomic setup claude` and `atomic setup codex`; the rest of the pack and
higher-level project generation follow later. Workspace member discovery
and shared-schema resolution are built; sharing atoms between members belongs
to M11b/M39b in v0.5.

Declarative atoms now use Astro exclusively. The production loader supports local
components, named slots with fallback content, frontmatter locals, template
literals, bounded TypeScript-shaped expressions, typed validators,
[TypeScript helpers](atom-files.md#typescript-helpers), which run in a fresh,
bounded V8 isolate in a short-lived child with the step's recorded clock, and
[literal Markdown imports](atom-files.md#literal-prompt-examples), which bind a
project file's text as authored prompt content.
On macOS, compiler and helper children have V8 heap limits, ArrayBuffer
budgets and a parent memory monitor, not a hard whole-process memory cap. The
compiler has a 1 GiB V8 heap limit, a 1 GiB ArrayBuffer budget and a 2.5 GiB
physical-footprint threshold;
a helper call defaults to a 128 MiB heap, 64 MiB of ArrayBuffers and a process
threshold of about 700 MiB. The parent requests a footprint reading every
2 ms while the child runs and kills it after an observed overage or an unreadable
running child. Native allocations outside those limits are stopped only if their
footprint is observed over the threshold; reserved address space and brief
peaks can escape the monitor. See the [compiler and helper limit details](../development.md#astro-compiler).
`atomic check` checks source and generates editor types, including
[types from shared schema files](atom-files.md#types-from-shared-schema-files); `atomic render` previews
prompts without a model for atoms without helpers; helper-backed atoms require
`--preview-helpers`, which makes a non-parity inspection preview. `atomic check`
compares opted-in prompt snapshots
for context-free model atoms without TypeScript helpers. Contextual snapshot
comparison awaits a frozen context manifest; helper snapshots await a recorded
step clock. Markdown and MDX atom frontends have been removed.
The Astro compiler and full JSON Schema gates execute in this repository; broader
workflow scheduling, interactive commands and integrations retain their staged status.

In the v0.4 `@atomic/tsx` SDK, a `<Tool>` declares its arguments with a Zod
schema and can omit the schema when it takes no arguments. The
[weather example](../../atomal/examples/weather/README.md) accepts a city
name from the model. The native host can compile captured MDX into a React
module with static imports and a source map. On Linux, `atomic run weather.mdx`
runs the standalone file with the bundled SDK and Zod, an implicit `<Agent>`,
a seccomp-confined renderer and a per-project SQLite journal. The CLI accepts
`--model`, `--model-base-url` and `--json`. General package resolution, TSX
entry files and standalone MDX execution on other platforms remain pending.

The workflow interpreter is built: a workflow file runs as one durable run, with
no rebuild, through sequential atom steps (Codex, lite and exec atoms), local
gates and `worktree: true` steps, which run a Codex atom in its own worktree at
the step's `base` and record atomic's commit in `steps.<id>.metadata.commit`.
A run keeps the definitions it started with. An atom step's `review` supports
one reviewer atom or a fixed two-reviewer coding panel with `require: all`.
Each reviewer produces a typed verdict in its own durable step. A request for
changes gives the author repair rounds; a rejection or exhausted rounds goes
to a person at a gate. `require: majority`, `ai-then-human` gate policy and
calibrated decision atoms are not built yet.

The local SQLite work graph accepts beads JSONL through
`atomic graph import <file>` and writes it through `atomic graph export`.
`atomic graph ready [--limit N]` lists committed items that can be claimed;
`atomic graph show <id>` displays an item's body, imported acceptance criteria,
notes, current blockers and
outgoing dependency edges. Both inspection commands accept the global `--json`
option and leave a missing database absent. For imported items, `atomic --json
graph ready` preserves Beads' issue fields and ready count fields; native items keep
Atomic's item JSON fields. The count fields follow the pinned SQLite Beads
v0.50.3 ready projection: its dependency and dependent counts are zero even
when edges exist, while comments are counted.
`atomic graph search <phrase-or-id> [--status <status>] [--limit <n>]` searches
committed titles, descriptions and released handoffs through local FTS5 indexes. An exact item ID,
including punctuation, resolves directly; title matches rank above matching
description text. Results contain the ID, title, status and plain-text excerpt.
The global `--json` option emits the same fields in `results`. SQLite maintains
the indexes on item changes and committed handoff releases; multiple matching
handoffs return one canonical item. `atomic graph search-rebuild` reconstructs
them from committed records. An older store upgrades to an empty item index in
the schema transaction, then fills it in resumable batches with a durable
cursor while new edits remain indexed. Preexisting handoffs are indexed in the
upgrade transaction.
Committed import and the human `graph create`, `link`, `claim` and `close`
commands require the enrolled operator credential; their writes verify it in
the graph transaction. Import refuses an unusable file as a unit, and repeated
imports leave matching items unchanged. Import redacts credentials in items,
comments and memories before storage. Native exports preserve success and
failure so conditional dependencies retain their readiness after a round trip.
An ordinary closed Beads item has an unknown outcome. `atomic graph import
--dry-run` and `atomic graph export` open the project store read-only. A
missing database stays absent, and older stores are inspected using a migrated
in-memory snapshot. These commands accept `--json` through the
CLI's global option. `atomic graph create` accepts `--request-id <key>` so a
person can retry a create with the same key and payload and receive the original
item. Without it, each invocation creates a fresh request. `atomic graph pin
<item>` admits an imported open epic
for graph runs after an operator approves the transition. `atomic graph
reconcile-failed <epic> --run <run>` lets that operator release a terminal
failed run's exclusive epic binding when it holds no graph item lease; the
corrected run can then bind without losing already closed children. `atomic graph policy set <item> --require commit` and
`atomic graph policy clear <item>` use the same credential to change a named
item's close rule. `policy show` is read-only and identifies an item rule or an
inherited legacy rule. `--require verified-commit` requires an exact
`--branch refs/heads/<name>`. `graph verify-commit` checks a recorded worktree
attempt against that branch before storing verified evidence. `graph criteria
set <item> --file <path>` accepts a bounded JSON list of `text`, `test`, `cel`
and `http` criteria from the enrolled operator; `criteria show` is read-only
and `criteria clear` removes the list. Imported Beads acceptance prose is
stored separately and is never executed as a criterion. The staged graph work
loop runs each executable item criterion after the author and before reviewers
or publication. Test and HTTP criteria require a runner that has verified
confinement and hides other projects’ scratch directories. On macOS a test
criterion runs under Seatbelt, and an HTTP criterion reaches its host
through its command's bridge, as any command that declares hosts does there. A failed criterion
enters a bounded repair round. Diagnostic text is redacted before atomic
checkpoints it or passes it to the repair model.
On criterion failure or before a human review gate, that loop records a
bounded, agent-trust handoff in the same transaction that releases its claim.
The next claimant receives the previous attempt, failure and lesson in its
author prompt. Atomic compares recorded Git tree entries with the next
claimant's base and marks each retained file changed or unchanged, without
passing object IDs to the model. If a candidate changes more than 128 files
or contains paths the handoff cannot safely represent, the note states how
many paths were omitted; the claim still releases.

`atomic run <workflow> --graph-epic <id> --lanes 1` works ready coding items
in order. The parallel child workflow machinery has separate durable steps
and Git worktrees, but the CLI refuses `--lanes` above one before creating
project state. Its process-local command slot covers backend commands only;
Codex shell commands and other Atomic processes do not share that slot. A
host-wide command pool must cover both paths before parallel runs are admitted.
`atomic runs resume` and `atomic serve` also refuse unfinished parallel graph
runs recorded by an earlier binary with the same durable layout.

`atomic goals list` and `atomic goals show` use the same read-only inspection
path as graph export. Graph JSONL preserves a pinned goal item and its child
links. To register it in the destination, an enrolled operator runs
`atomic goals add <name>` with the local `goals/<name>.goal.yaml`. This
activates the restored goal using that definition. Repeating the command for
an already registered goal preserves and reports its current active or paused
state. The v0.2 local graph and goal path uses SQLite; PostgreSQL graph storage
belongs to the later team/server stage.

The staged `atomic delivery start` command reads a committed graph coding
item's accepted candidate, two clean independent reviews, self-review,
control proofs and trial merge before opening an enrolled-operator gate.
`atomic delivery resume` applies the approved push, pull request and queue
requests through an operator-installed adapter in private project state. Each
request has a durable intent and an exact remote receipt; an ambiguous result
parks for reconciliation and is never sent again merely because the process
restarted.
After enqueue completes, delivery records an initial read-only queue lookup.
`atomic delivery observe <delivery-run>` refreshes it against the frozen plan
and applied receipts. One row per delivery run holds pending, merged with provider event
time and merge SHA, dropped with provider event time, or a failed observation.
The command can be rerun after a restart; terminal events are immutable. It
uses the approved source and receipts even if the operator has since replaced
or removed `delivery/target.json`, the source item has reopened, or the local
delivery run is marked failed after an applied enqueue. An initial observation
store failure leaves the checkpointed read in the delivery run output, but may
leave no observation row; rerun `delivery observe` when the store is available.
It does not retarget a stacked change or
resolve a queue conflict. Like delivery itself in v0.2, observation uses the
local SQLite project store. An operator can refresh later outcomes with
`atomic delivery observe`; `atomic serve` also refreshes one due observation
for this project at a time through the protected read-only adapter. A pending
read is due again after 30 seconds; an unavailable or inconsistent provider
gets capped retry backoff up to five minutes. The recorded timestamp and next
due time distinguish a stale pending read from an observed merged or dropped
event. Terminal events remain immutable across restarts. Polling does not repeat
push, pull request, enqueue, or model work.
An incompatible local run record is deferred durably, leaving its last
observation visible while later due rows proceed.

A `coding: true` worktree step now requires a sibling `review.self_review`
turn before each independent review. atomic computes the candidate's patch
from its recorded base and commit with its hardened git runner, checks the
ten-item typed checklist evidence, and gives the reviewer that evidence and
the patch as external data. The host pins the original admitted revision,
reads its decision inventory and control rows, and selects touched controls
from the candidate diff. Missing inventory, omitted rows or decisions, and
uncertain path aliases stop review. The reviewer also receives this host
inventory and verified control results as external data. See
[coding reviews](workflow-files.md#coding-reviews).
Coding review requires a trial merge and checks against protected main.
Before each unfinished self-review or reviewer turn, atomic re-reads that
branch head. If it advanced since the recorded trial, the new turn stops and
the operator starts a new run; completed review turns remain checkpointed.

`atomic init`, `atomic run`, `atomic runs resume`, `atomic runs show`,
`atomic config --explain` and a local foreground `atomic serve` are built.
For v0.3, `atomic serve`, and bare `atomic` in a project, serve the local web
console from the binary on loopback (`atomic serve` not on a shared store unless
`--console-addr` is given; bare `atomic` on any store), its Overview, Runs,
Timeline, Decisions, Work graph, Goals, Atoms and workflows, Evals and
Configuration screens on the project's own runs, gates, questions, parks,
items, goals, definitions, kept eval reports and settings
([guide](../guides/local-console.md), [CLI reference](cli.md#the-local-console)). A link printed on atomic's own
terminal opens a browser session once, within 10 minutes, and the session
lapses after 12 idle hours; everything under `/api/v0/` needs that session's
cookie and the page key the console's own tab holds, and a write also the
console's own origin and the session's CSRF token. Its read API, `/api/v0`, answers runs (listed, and one at a time), gates, parks,
the work graph (ready, show, search), goals, the project's atoms and workflows,
the eval reports `atomic eval` kept and the resolved configuration in the
matching `--json` commands' shapes, with conditional GET; `atomic runs list` and
`/api/v0/runs` list the project's runs, and `atomic definitions` and
`/api/v0/definitions` its atoms and workflows, and `atomic evals list` and
`/api/v0/evals` its kept eval reports. On Linux and macOS, with
the operator's credential enrolled, its Decisions screen approves, rejects,
answers and releases through the same path as `atomic gates` and `atomic parks
release`; elsewhere its controls are shown disabled with the reason. The timeline
links to no trace backend yet.
For v0.3, `atomic exec` is built on Linux and macOS: Codex's non-interactive
mode, linked unmodified, on one prompt in the working directory under session
permissions, with Codex's flags, `--json` event stream and exit codes
([CLI reference](cli.md#one-prompt-with-codex)). It runs Codex's app-server
inside the command, not attached to a running atomic's, since Codex's
non-interactive mode has no remote mode at the pinned revision; it saves no
session; and it refuses a ChatGPT sign-in. On Linux and macOS, the release
test runs an `atomic exec` command that writes a file in its working
directory. The sandbox blocks a read of atomic's private state and a write
outside that directory. The broader `atomic exec` integration suite runs
on Linux. Windows is refused.
For v0.3, every Codex atom runs as a thread on Codex's app-server, which
atomic hosts in its own process: one server for each Codex home and sign-in a
process uses, listening on a Unix socket advertised in the project's state
directory, `app-server-<pid>-<n>.sock`, a link to the socket Codex keeps in
`/tmp/codex-daemon-<uid>/`, whatever `TMPDIR` says (on Windows the socket
itself, `<pid>-<n>.sock` in `private\app-server\` under the atomic home, a
directory atomic makes with an access list that admits the current user alone).
atomic's own client drives the thread over
that socket, and builds the thread's configuration, extensions and instructions
itself, as it did before. Each thread is named for its step and run
(`<step> · <run id>`), is kept in memory for as long as the server runs and
never written to disk, and carries the session source of Codex's terminal
client. When its conversation ends the thread is shut down and waited for, 60
seconds after a turn that answered and 10 after one that failed or was cut
off, or the step fails; a thread whose step was abandoned is shut down too. The server installs no logger of
its own and none of the skills bundled with Codex. It creates its state
databases in the private records, `state_5`, `logs_2`, `goals_1`, `memories_1`
and `queue_1` (each a `.sqlite` file), and none holds anything a turn sent.
Any client of the same user that reaches the socket can read, resume and start
turns on atom threads. No command atomic runs can: a Codex atom's turn's,
`atomic exec`'s, and an exec atom's, on the local backend or in a runner
process, with declared hosts or none, all run under Codex's sandbox, which
hides `/tmp/codex-daemon-<uid>/` from them, so the socket can be neither
looked up nor connected to, through its link or by its own path. The sandbox
suites check this on Linux, and on macOS, where Seatbelt hides the directory,
for exec atoms and for a Codex atom's turn.
A Codex atom given atomic's graph tools (a step that claims a graph item and
runs in a worktree, narrowed to the ones its file's `tools.atomic` names when
it names any; see [atomic tools](atom-files.md#atomic-tools)) reaches them through atomic's `atomic` MCP server, not as
tools of its own thread: one server for each hosted app-server, on a loopback
port, speaking MCP's Streamable HTTP with rmcp at Codex's pinned revision. The
thread's configuration names the server with a bearer token
drawn for that thread and forgotten when it stops, with the MCP sessions it
opened; a request without a token the server knows is refused, a session
serves only the token that opened it, and each call is served with the tools
of the thread its own token was drawn for. Codex's MCP client cannot be told
to skip proxies, so a turn whose requests to the server it would send by a
proxy is refused before its thread starts, naming `NO_PROXY` as the fix. The
decision is the client's own, asked of the same matcher: the proxy variables
(`HTTP_PROXY` or `ALL_PROXY`, in either case, the first of each pair that
holds text, with `HTTP_PROXY` ignored in a CGI request) and, on macOS and
Windows, the system's proxy settings, whose bypass list it does not read, so a
system HTTP proxy there refuses the turn unless `NO_PROXY` names `127.0.0.1`.
The server holds at most 128 connections and closes one that sends no request
headers within 10 seconds; another process of the same user that holds all
128 makes every atom thread given atomic tools fail to start. A call whose
caller sends MCP's cancellation notice is dropped where it stands once the
notice arrives. If the server cannot listen when its app-server starts, only
threads given atomic tools fail, until the process is restarted. The server lists only model-safe tools:
`graph_ready` and `graph_show`, and the proposals `graph_create`,
`graph_close`, `graph_dep_add` and `graph_remember`, which land in the
attempt's private candidate batch and commit nothing; and, for an atom whose
file lists them, `workflow_status`, which reads only its own run and the runs
it started, and `workflow_start`, which records a start of one of the
workflows its file lists, started only once the step is accepted and charged
to the starting run's budget (see [atomic tools](atom-files.md#atomic-tools)).
A thread offered any
other name does not start. Every call's arguments are checked against the
tool's full JSON Schema before the tool runs. The model sees the tools in the
`mcp__atomic` namespace, and a client of the socket can call them on an atom's
thread, as that atom, with `mcpServer/tool/call`; a thread another client
starts has no `atomic` server. Message tools are not on it yet, and a person's
own session cannot call `workflow_start` or `workflow_status`. `atomic-admin`, the server for the
human-only actions, is built for gates on Linux; see below.
On a ChatGPT sign-in the server also looks up, at the ChatGPT backend and only
over HTTPS, the workspace the sign-in routes to, as Codex's own clients do.
The process that holds the project's execution lock also names its server
`app-server.sock` in the state directory, on Linux and macOS, so a stock
`codex --remote unix://<state>/app-server.sock` attaches to whichever process
that is, lists and follows the atoms' threads and answers their approvals
(see [attach a Codex client](cli.md#attach-a-codex-client)); whoever takes the
lock removes the link the last holder left. `atomic serve` and bare `atomic`
start that server when they start, before any atom runs. A second bare
`atomic` in the project looks for that server first, and the execution lock
decides: refused it, bare `atomic` starts no control plane of its own, says
where the running one's server answers, names its console and exits (or
serves the console alone when that process serves none); given it, it runs the
project, whatever answered at the link. On a terminal, on Linux and macOS,
bare `atomic` opens Codex's terminal client, linked from Codex unforked, on
the server at the project's link: its own in all-in-one mode, where closing
the client stops the runtime and releases the lock, or the holder's when it
attached, where closing the client leaves the holder running. The client opens
a new session in the directory atomic was started in; while it is open, the
process's standard error goes, redacted, to a private log, and atomic keeps
its redacting panic hook in place of the one Codex's client installs. Off a
terminal and on Windows, bare `atomic` opens no client. On a terminal in a
directory with no manifest it does the same for that directory, whose state is
kept under the atomic home as a project's is, so the session edits and runs
the directory's code there; anywhere else it prints help there. Attaching to a remote
control plane is not built yet. A thread a client starts on that server
without atomic's key, the person's own session among them, is configured by
atomic as an atom's thread is, each time one starts: workspace-write in the
project, no network, approvals asked of the person, and everything atoms'
commands are denied denied (private state, credential places, scratch
directories, the Codex home's files), in the project's root,
whichever started the project's server first, `atomic serve`, bare `atomic` or
an atom's turn (one in a step's worktree included); such threads are
refused on Windows. `thread/fork`, and `thread/resume` of a
thread that is not running, are refused there. Codex's client fetches an
announcement as it starts. It would also ask the model for each session's
title and for recaps of it; atomic's server refuses the hidden threads it
starts for those, so neither model call is made. The server stops when its
process does. On Linux and macOS, an atom that declares
`approvals: attended` asks before each command its turn runs that Codex's own
rules do not allow, and waits, an hour at most when its budget sets no time
limit, for a client to answer; atomic's own connection answers none. Attended
covers commands only: every file change made with Codex's patch tool, which
asks under `untrusted`, is refused before anyone is asked and never written,
since Codex would apply an approved one outside the sandbox. atomic also
refuses, before anyone is asked, every approval that would take a command out
of its sandbox or give it more, and takes from a client only an approval of
that one command, a refusal or a cancellation, so an
approved command still runs in the atom's sandbox and no rule is kept. An
attended turn is refused on other systems, on a server the project's link
does not name and with a sandbox that denies nothing. Any process of the same
user that reaches the socket can answer; on Linux and macOS no atom's command
can.
Approvals are not recorded in the step's human actions yet. Windows has no
such link: a client there needs the server's own socket.
`--profile` on `config`, `check`, `run`, `eval`, `serve` and `runs resume`
selects a project or workspace member's `atomic.<profile>.yaml`, with
`ATOMIC_PROFILE` as the fallback; invalid names and missing selected files
are refused. A project's profile cannot select the operator's database URL
or API key variable. See [configuration](configuration.md#the-layers).
`atomic init` writes a manifest, a lite atom with its schemas, a one-step
workflow and an eval case: at the top of an empty directory, or under
`.atomic/` in one that already holds code. With only `OPENAI_API_KEY` set, or a
local Ollama running, the new project runs with no configuration. `atomic run` takes an atom or workflow by name, by file or with
`--project`, and input from a file, standard input or `--data`; a run cut short
continues with `atomic runs resume <run-id>`, or under `atomic serve`, from its
checkpoints. A workflow that changes code runs only bound to a fixture
repository and revision (`--fixture`, `--fixture-rev`): its worktrees come
from a snapshot of that commit in the state directory, never from your
checkout. One process at a time executes a project's runs. Errors carry a
description and an action, separately in `--json` output. `atomic gates enroll`,
`list`, `approve` and `reject` decide gates from a second terminal; a gate
decision counts only with the credential its person enrolled. `atomic run` and
`atomic runs resume` prompt at the terminal for each gate their run reaches, and
question gates (`ask` with a typed `answer`, `remember`, and a default when time
runs out) are built; `atomic gates answer` answers one from another terminal.

On Linux, the process that runs a project's work (`atomic run`, `atomic runs
resume`, `atomic serve` and bare `atomic`) also serves `atomic-admin`, MCP on
a Unix stream socket, `admin.sock` in the project's private state directory
(`$ATOMIC_HOME/private/<project>/`), which every atom's sandbox denies. Its
tools are `gates_list`, `gate_approve` (with a question gate's `answer`) and
`gate_reject`; a decision names a `command_id`, so a call sent again returns
the first result and acts once, and another decision on a decided gate gets
the decision that won. Every `tools/call` carries the operator's credential,
and is refused unless it is the one the operator enrolled, before anything is
read; an account with no credential is refused in the same words as a wrong
one. It is driven only by a person's own command, `atomic gates`: no atom
thread is offered its tools, Codex's app-server does not reach it, and it is
never to be configured into an agent or any MCP client a model drives. While
it answers, `atomic gates approve`, `reject` and `answer` send their decision
there, with the credential from the configured store, and only to the process
that holds the project's execution lock; when nothing answers, or the
connection fails before the decision is sent, or another process answers,
they decide in their own process instead, as before. A connection has ten
seconds to open its session and is closed after two minutes of silence, and
the server holds 16 at most. So in Codex's terminal client, in the session
opened in the project, a person decides with `!atomic gates approve
<gate-id>` (`!atomic --project <root> gates approve <gate-id>` from a session
whose directory is elsewhere); a `!` command runs as the person, outside
every sandbox. Run control (cancel, retry, fork, pause), taking an atom over
and settling an unknown outcome are not on it yet, nor is a durable journal of
its commands beyond the gate store's own. A server that cannot start is
reported and the process goes on without it. On macOS, the gate commands
record decisions directly using the enrolled operator credential. Windows
refuses credentialed gate decisions.

Codex atoms can run on a ChatGPT sign-in (`atomic model login`, `model status`,
`model logout`), kept in the OS keyring or the opt-in credential file store, on Linux
and macOS, for the developer's own runs: a shared store and `atomic serve` refuse it.
Lite atoms need a model endpoint and say so.

A project's artifact store takes a lock in its private state while it is
written or swept. A run that finds it held by another process, such as a sweep,
as it pins its definitions or gives an exec atom's command the artifacts its
input references, says so (a pin once a run, an exec step once each time it
waits), waits and tries again for a bounded time (about 7.4 minutes with the
store's 30-second wait: 11 tries and the pauses between them), then stops,
recording nothing and running nothing, and is run again. A process that is
stopping waits out no more pauses between tries, though a try already
waiting on the store's lock runs to the end of that lock's wait. Such stops never count toward dead-lettering the
run, however many there are; each spends one of durare's recoveries of the
run, and once they run out the run waits for `atomic runs resume`. The files
a command hands over are stored after it has run: a store held then is
waited out a few times, and past that the step's outcome is unknown, as
after a crash there.

`atomic run` keeps the content its input names from a sweep until the input
is recorded. Before the run starts, it holds each artifact the input names
and marks it as just written, under the store's lock. Holding and marking
share one wait for the lock, the store's 30 seconds: a sweep holding it is
said once and waited for, and if it holds the lock longer the run is refused
(`store.locked`); Ctrl-C while it waits stops the run (`run.stopped`). A field
the workflow's input contract types as `atomic:artifact` that names content
the store does not hold, or content a sweep removed after the store was
listed, refuses the run (`run.input_missing`), and one naming content the
contract does not allow there refuses it too (`input.invalid`); the first
such field is the one named. A reference in free text is held if stored and
otherwise left alone. Either way nothing is recorded.

A sweep also keeps the content a gate's decision names, in a question's answer
or an approval's comment, from the moment it is decided, before the run that
asked wakes and records it, and anything else a gate or an entry of the
feedback log names, such as a question's default, for every project's gates
in the store, not only the project that sweeps. `atomic gates answer` and
the other deciding commands hold what the decision names, and mark it as just
written, while the decision is recorded, so a sweep that read the gate store
just before keeps it too; a decision naming content a sweep removed meanwhile
is refused, with nothing recorded. A gate store the sweep cannot read fails
the sweep, and nothing is removed.

`atomic serve` also runs on PostgreSQL (`ATOMIC_DATABASE_URL`) when the process
has an executor identity (`ATOMIC_EXECUTOR_ID`). `atomic runner` and
`--runner process` run exec atoms' commands in a separate process with an
exit-code contract; Codex turns and their shell still run in the control
plane's process, and a runner reached over the network is not built yet.

Every atom run goes through the execution backend: once its prompt is
rendered, which runs the atom's helpers, it opens a workspace there before any
model call or command, and closes it however the run ends, including a panic or
a cancelled run, and only once a command running in it has ended. A backend
with no room for a workspace makes the run wait, recording nothing and saying
on stderr that it waits, and the run goes on once there is room. atomic's own
writes for a step that find the disk or a quota full, making its run's build
caches or the directory its worktree goes in, wait the same way. A checkout git
cannot finish, for a full disk or anything else, fails the step with what git
said, and the run ends failed; once space is freed, start it again. Each of
these waits, and the wait for the backend, keeps its own clock, so a worktree
step may wait up to three times its limit: for its caches, its worktree's
directory and its workspace. Without a limit, a step whose own writes find the
disk full waits for as long as it takes, saying so on stderr every ten minutes.
With the
`backend_wait` setting (`--backend-wait <seconds>`, `ATOMIC_BACKEND_WAIT`) it
waits at most that long: `atomic run` and
`atomic runs resume` then stop with exit code 75, the run unfinished and nothing
recorded, for `atomic runs resume` to continue, and `atomic serve` sets the
step aside and keeps trying, at most 30 seconds apart, so the run goes on once
there is room. A signal ends a wait at once, and a workspace that opens as the
process stops is closed again before anything runs in it. The
local backend is the only one with a Codex shell, and
it states that its workspaces are durable. A backend that states anything else,
or a value atomic does not recognize, is treated as ephemeral, and a workflow
with a `worktree: true` step is refused on it before anything runs.

A command an atom runs, whether an exec atom's or one a model runs in a Codex
turn, gets the platform's core variables and what the atom declares, never
atomic's own environment or its credentials. Nor does it get the descriptors
whatever started atomic left open, such as a CI runner's pipes or a shell's,
an editor's or an agent's files and sockets: on Unix, atomic marks every one
past the standard three close-on-exec as it starts, and so does Codex's Linux
sandbox helper before it starts a command, so a command holds only what atomic
hands it. That includes descriptors handed to atomic on purpose, such as
systemd's socket activation (`LISTEN_FDS`) or a `make` jobserver: none reaches
a command, or another program atomic starts. On Linux, atomic uses
`close_range`, or, on a kernel before 5.11, the list in `/proc/self/fd`; where
it has neither, atomic does not start, and the helper does not start the
command. Codex's process launcher also marks, as far as it can, what a turn's
commands would inherit close-on-exec. On macOS atomic marks them from
the list in `/dev/fd`. With no sandbox helper there to close them, it also
marks every descriptor its process holds close-on-exec in each exec command's
child, before `sandbox-exec` starts, so a program that embeds atomic's
libraries does not leak its own descriptors either.
Tests on macOS show that an exec atom's command holds none of them, run on
atomic's own backend or through a runner, or confined by a library caller,
and that a Codex turn's command, run under Seatbelt, holds none of them
either. Windows, where a process
inherits handles rather than descriptors, is not covered. A turn's commands run with no
login shell; a `workspace-write` turn's `HOME` (and `ZDOTDIR`) is a private
scratch directory of the attempt's own, a `read-only` turn's `HOME` is
`/nonexistent`, where nothing may be (the turn does not start if anything is
there, and neither does any git atomic runs itself, so every run stops on
such a machine), so its shell starts without a word about a home it cannot read, and
their `TMPDIR` is a directory inside the scratch directory, so no shell
startup file runs and no other turn, of the project or another project of the
same atomic home, can see, add, change or remove what a turn keeps in its
`HOME` or temporary directory: every project's scratch directories, those of
`atomic run`, `atomic serve` and `atomic eval` and those of `atomic debug
codex-prompt` and `atomic debug probe`, are kept in the atomic home's
`scratch/`, which is denied to a turn's commands whole, apart from a
`workspace-write` turn's own directory. A `read-only` turn, which may not
write its own, cannot reach it at all, not even to list it, nor its `TMPDIR`
or `CARGO_HOME` there. Apart from macOS, whose own sandbox denies them, only
Codex's Linux sandbox helper, which the `atomic` binary provides, can deny
them, so a process without it refuses the turn instead of running it. On macOS
a turn's commands run under Seatbelt, and its tests show they read none of the
places in your home where credentials are kept, through a link or not, nor any
descriptor atomic was started with. Native macOS tests cover both `read-only`
and `workspace-write` turns. Commands in each can read the project file, but
Seatbelt refuses reads of the project's private database, the credential file
store and a file in another project's scratch. These turns run with network
access restricted. A `workspace-write` turn writes a home of its
own there too, and a tool that walks a full path down from `/`, such as
`mkdir -p "$HOME/.cache"`, works. On macOS a command can read the arguments
and initial environment of other processes running as the same user.
The `atomic` binary protects its own initial environment at startup (see below).
On Linux the sandbox helper refreshes denied paths before each command
starts. On macOS the binary's Seatbelt launcher performs the same check.
A library caller that uses Seatbelt directly keeps the paths from the start
of the turn. An exec atom's command, which has a scratch
directory of its own too, is kept out of the others in the same way, its own
apart, on Linux and, under Seatbelt, on macOS (Windows refuses exec atoms'
commands). (Codex's sandbox keeps its registry of the mount
points it makes in a directory every turn of the project shares, which no
turn's command may write.) Tools found through `HOME` are therefore not found: cargo's registry and tools, pyenv, nvm,
Maven's `~/.m2` and the like. Every Codex turn's `CARGO_HOME` is `.cargo` in the
attempt's own scratch directory. A worktree step's turn, and an exec atom's command in a run, is also pointed at
its run's own build caches, removed when the run ends, finished or failed, with
a Cargo target directory for each worktree and each exec step, and at your rustup
toolchains, read-only, through `RUSTUP_HOME` (see
[worktree steps](workflow-files.md#atom-steps)). Otherwise, as for a Codex atom
outside a worktree or an exec atom in an eval, an atom names what it needs in
its `env`, as in `env: { RUSTUP_HOME: '/home/me/.rustup' }`. An
exec atom's command gets its own scratch directory as `HOME` and `TMPDIR`.
Scratch directories live in the atomic home's `scratch/`, one directory per
project, where no sandboxed turn may write; atomic refuses to run when that
would be under `/tmp`, `$TMPDIR` or the project. The scratch directories an
older atomic kept in a project's state directory are denied to every turn too,
until atomic next starts in the project and removes them: what attempts of
processes that no longer run left there goes then, and a directory that still
holds a live attempt, as of an older atomic still running, stays, and stays
denied, until a later start. A turn's shell always runs on the machine its backend
names; `CODEX_EXEC_SERVER_URL` and an `environments.toml` in Codex's home have
no effect.

`atomic run` and `atomic serve` do not read public context settings yet, so they
refuse a step whose atom declares a context.

On Linux, atomic has verified that no atom's commands can reach the gate store
or the credential: a Codex turn's commands and an exec atom's alike run under
Codex's sandbox, which denies them the atomic home's `private/` directory, where
every project keeps its database, its execution lock and its context
checkpoints, and every project's
Codex records; the credential and key directories; the default atomic home's
data and configuration when `ATOMIC_HOME` points elsewhere; your own atomic
configuration directory; the places in your home directory where credentials,
shell startup files and history are kept, and the profiles and caches of the
browsers atomic lists, read and write (under both `$HOME` and the home
directory the system records for your user, and wherever the variables that
move them, such as `XDG_CONFIG_HOME`, `GNUPGHOME`, `CARGO_HOME` or
`KUBECONFIG`, put them); workload credentials (the files AWS's, Azure's and
Google's credential variables name, the token files, certificates and keys
Google's credentials and certificate configurations and AWS's profiles name,
with the whole volume when such a file, or what a link to it leads to, is in
a Kubernetes projected volume, so a rotated token stays denied, and
`/var/run/secrets`, `/run/secrets` and systemd's `/run/credentials` whole); and what a link among them points at, up to four
directory levels inside a denied directory (except a device, anything under
the system's program, library and device directories, and, for a link found
inside a credential place, a program or a directory someone else owns);
the kernel keyrings; the network, unless an exec atom declares the hosts it
reaches, and then all but those, which it reaches through atomic's proxy, at
most 64 connections at once unless `exec.connections_per_command` says
otherwise (see [network access](atom-files.md#network-access)); and
sockets. Cargo's own configuration is
not among them, so a registry token kept there rather than in
`credentials.toml` is not protected. A command does not start when a denial
would cover its working directory or a directory it may write, apart from its
own scratch directory, which a denied scratch root covers and which is opened
to it again, or when a
denied place or a linked secret lies two or more levels inside a directory it
may write, or when a denied place is itself a link inside a directory it may
write, which a command could remove to read what it points at; a place that
has become such a link since the list was built stops the next command too.
What Codex records of a project's threads, its state databases and
its logs, is kept with the project's private state, in the atomic home's
`private/`, which every project's commands are denied; its Codex home keeps
no thread records, and its helper links are the only part a turn's shell
reads. Records an older atomic left in a
project's Codex home move there when atomic next starts in that project, so
until then another project's commands can still read them. atomic makes the list when a
turn or an exec step starts: a place on it that appears while a command runs
is denied only to the commands that start after it, and so is what a link
made after the list inside a denied place points at: each command looks for
such links again as it starts, and one made while a command runs is followed
from the next. On macOS atomic starts every Seatbelt-confined command, a
turn's and an exec atom's, through a launcher of its own, which looks for such
links the same way before it starts `sandbox-exec`, and adds a rule denying
what each points at to the command's policy. Credentials kept
anywhere else are not covered. An
exec atom's command may write only its scratch directory and its run's own
build caches, which no other run's command may write, though one can still read them by their path, and which go when the run ends, and only read the artifacts it is given there; `--runner process` confines it the same way. It runs in a process
namespace of its own, so it can neither see nor signal atomic, its runner or
any other process outside, and in a session of its own, with no controlling
terminal and a `/dev` and `/proc` of its own, so it cannot type into, read or
draw on the terminal atomic runs in, whether through `/dev/tty`, the
terminal's path in `/dev/pts` or another process's descriptors. A step that runs commands
needs bubblewrap and unprivileged user namespaces there; a bubblewrap older
than 0.9, without `--argv0`, as Ubuntu 22.04 ships, works too, since Codex
runs the sandbox helper through a link atomic keeps in its own state, by its
path, which no command can write. Where the sandbox
cannot start, `atomic run` and `atomic runs resume` stop, saying what it needs,
before the step runs and without recording an outcome, and the run continues
when resumed where the sandbox can start. `atomic serve` instead sets that run
aside, unfinished, says so, and goes on serving the others; it tries the
sandbox again, first after a few seconds and then at most a minute apart, and
the run goes on once the sandbox starts. A sandbox that fails in a way that may pass, such as
on a full disk, makes the step wait, as a backend with no room does. Atoms that run no commands run as usual. When atomic
stops with commands still running, on Linux it ends every process they
started, inside their sandboxes too, before it exits and frees the project's
execution lock. On macOS it does the same for every process that still
descends from atomic, one in another process group or session included, and
waits for each to end. macOS has no process namespace and no subreaper, so a
process whose parent ended before atomic stopped has gone to launchd, and it
may outlive atomic and the lock. On macOS a
standalone exec command runs under Seatbelt, the macOS sandbox, with the
policy Codex writes for the same permissions as on Linux. The macOS sandbox
suite shows such a command cannot read a project's database or write a gate
decision into it, cannot read the operator credential store, a ChatGPT
sign-in, another project's database or a key in your home directory, and
cannot open a socket or a network connection. Seatbelt does not stop a
command reading another process's argument area, which holds the environment
that process was started with, so atomic moves its environment out of its own
area when it starts and refuses to start when it cannot; the macOS sandbox
suite shows neither an exec atom's command nor a turn's finds atomic's
credentials there. A command whose atom declares
hosts reaches them on macOS through a bridge of its own in front of the
proxy, which passes on only its own processes' connections (see
[atom files](atom-files.md#network-access)); the macOS sandbox suite shows it
fetches from the host it is given, is refused another, opens no connection
of its own and holds no proxy token, and that its bridge closes a
connection from a process outside the command. On Windows,
atomic refuses standalone exec commands and credentialed gate decisions. On
macOS, operator credentials are kept in the login keychain or the opt-in file
store, and the macOS sandbox suites show that neither an exec command nor a
turn's command can read a keychain item, the keychain files or the file
store.

An exec atom's command hands large results over by reference: it writes a
file to its outputs directory and names it in its output, and the next step's
command reads it from its inputs directory, a read-only copy (see
[atom files](atom-files.md#large-results-go-by-reference)). A file may be 1 GiB
and a step's files 4 GiB, unless `ATOMIC_EXEC_MAX_FILE_BYTES` and
`ATOMIC_EXEC_MAX_STEP_BYTES` say otherwise. Only exec atoms hand files over;
a Codex atom's turn does not yet.

A `workspace-write` atom cannot write `/tmp`, `/var/tmp` or `$TMPDIR` as atomic
found them: its commands' `TMPDIR` is the turn's own one above. A tool
that ignores `TMPDIR` and writes to `/tmp` directly, such as a JVM's default
`java.io.tmpdir`, fails there; point it at `$TMPDIR` (for the JVM,
`-Djava.io.tmpdir=$TMPDIR`).

Several authoring aids arrive in stages. Eval cases, in YAML and in JSONL files,
are loaded and checked, and the eval runner reports pass rates against each
atom's threshold and scorer means against their minimums and a baseline; the
`atomic eval` command runs it from the terminal, from cassettes or `--live`, and
fails CI below an atom's threshold. It has no judge to run scorers with yet, so an
atom with scorers fails unless `--allow-unscored` is given, and `--baseline` is
refused. Its live calls are metered in the usage ledger under each atom's budget.
Until fixture worktrees exist it refuses an atom that could write: a Codex atom
with a `workspace-write` sandbox, and an exec atom that does not declare
`effects: { external: 'read-only' }`, whether it declares `idempotent` or
nothing. It runs Codex atoms only live, with `--no-cassettes`. It lists what it
refuses, runs the rest, and fails unless `--skip-refused` is given. A
recorded workflow-file run can be replayed from its checkpoints as a new run:
each atom step is served the result it published, with no model call and no
command run, while gates open again, titled as a replay's, and wait. A replay
never runs an atom live: a step with no published result, or whose input differs
from the one it was recorded with, fails it, and a run recorded under another
layout, or whose results make writes, is refused. The served results do not take
over the recorded run's model threads. A step that maps a gate's `decision` cannot
be replayed past that gate: the new decision's time, decider and comment differ
from the recorded one's, so the step's input does too. The `atomic runs replay` command that
starts one is not built yet. Compact schemas, variants, the `--plan` cost preview, declared effect caps
and the staged `--effects preview` mode are planned for v0.5. The `file` tag
follows with code context in v0.7. The committed `atomic.policy.lock`, and
`atomic import` and `atomic export`, are planned for v1.0.

The v0.2 host controls proof, criteria checkpoints, graph lane model choices,
and parallel graph child workflows change the durable pipeline layout from
`atomic.pipeline.7` to `atomic.pipeline.11`. An unfinished run recorded under
`.7`, the staged `.8` or `.9` layouts, or `.10` is not resumed or replayed by a
`.11` binary. Finish it with the matching older binary, or inspect its
completed effects and start a new run under `.11`.

Mermaid diagrams written by hand in docs need nothing from Atomic. The
[diagram exporters](../guides/diagrams.md) for workflows, the work graph and
runs, their `--view risk` and `--view cost` views and the stale-diagram check are
planned for v0.5; literal `mermaid` fences in atom instructions are built. Rendering in the web
console follows at v1.0.

[Recorded decisions](manifest.md#recorded-decisions) in the manifest and the
`atomic stale` command that evaluates them are planned for v0.7.

Running an atom by the path to its file, and passing input with `--data` or on
standard input, are part of the v0.1 `atomic run`. `atomic curl` arrives with
the HTTP API in v0.5. [Code on the Deno runtime](../guides/scripts-and-cloud-sdks.md) is partly
built: an exec atom's [`exec.script`](atom-files.md#scripts-on-the-embedded-deno-runtime)
uses the exec backend, with `env`, `network.allow` and `effects`, and the manifest's
`runtime.deno.lock`, `minimum_dependency_age` and `allow_packages`.
[`atomic runtimes lock`](cli.md#lock-a-projects-script-packages) is built for
exec scripts: it writes the lockfile from the npm packages they import,
resolved from the registry the project's `.npmrc` names under the minimum age
and the allowed packages, and fills the package cache their runs load from.
[`atomic runtimes install`](cli.md#lock-a-projects-script-packages) is built
too: it fills the package cache from the lockfile, from the registry or, with
`--from`, from an archive checked against the lockfile. The manifest's
`runtime.deno.install_scripts` and `audit_permissions` are refused by name in
v0.3 and planned for v0.5. Separate SDK scripts, `.atom.ts` code atoms (and
locking their imports), the atom's `runtime.deno`, named credentials,
`atomic test` and atoms that mix code with prompts are planned for v0.7. No
Deno executable is downloaded, installed or called: `runtime.deno.binary` is
refused. The runtime they run on is
built for Unix and tested on Linux: Deno's runtime crates, embedded in the
atomic binary, run a script in a child process of atomic with Deno's
permissions built from a declaration (the hosts it may reach, the variables
it may read, the project, inputs and package cache it may read and the
scratch directory it may write; Deno's permissions refuse atomic's state
directory), under a frozen lockfile, with no import from a URL and nothing
downloaded at run time. Those checks run inside the child and are not a
boundary against links made by other processes; the OS sandbox around the
child is. The exec backend selects Codex’s Linux sandbox or macOS Seatbelt.
The sandbox keeps the script out of atomic's private state and its declared state
directory, lets it write only its scratch directory and gives it no network
but the sandbox's proxy to its declared hosts, whatever Deno's permissions
allow. A backend that cannot confine the script or protect atomic's private
state refuses it. Windows reports that the embedded Deno runtime is unavailable. A script reaches its declared hosts with `fetch`
alone, through the sandbox's proxy. No Deno
executable is downloaded or called. A plain
`exec.command` is v0.1.
TypeScript workflows follow in v1.0.

Budgets are partly built: the `budget` field on atoms and workflows, its
configured defaults and price table, and the durable usage ledger that reserves
each model call before it is dispatched, and each exec atom's command, by its
active time, before it starts, settles each once, and parks a run that reaches
a cap. A released park admits the call again against the caps as stored.
`atomic parks list` and `atomic parks release` let the local operator, with
their enrolled credential, raise a cap and release a park, recorded with who did
it. Each park is recorded with the project whose run parked, and on a
PostgreSQL store several projects share, both commands see only the current
project's parks: releasing another project's park is refused as a park that
does not exist. A project is told apart there by its manifest's name (its
directory's name, with no manifest) together with an id that comes from its
path. Two projects are the same project only when both match, so a project
renamed, or checked out at another path, is another project, whose parks the
old one's commands no longer list or release. Two different projects that
share both a name and a path, such as the same `/app` in two containers, are
one project there: give them different names. A manifest that is there but
cannot be read or is not valid stops these commands, rather than have them
use another key: so does an `atomic.yaml` that is a directory, a link to
itself, to nothing or through a file, or one atomic may not look at, which
is not taken for no manifest. A local SQLite store is the project's own, so a park recorded
there before atomic kept parks' projects, or under an older name of the
project's at the same path, becomes the project's when atomic opens the store:
on one, a rename strands no parked run. On a shared PostgreSQL store
such a park is no project's: no atomic command lists or releases it, its run
stays parked with its record kept in the store, and the work goes on only as a
new run, started again with `atomic run`. Stop every atomic process that uses a
shared store before upgrading it, so that none goes on recording parks without
their project.
Runs and their gates are kept apart the same way. Each run is recorded with its
project as it starts, and on a shared store `atomic gates list`, `approve`,
`reject` and `answer` see only the current project's runs' gates, and `atomic
runs show` and `atomic runs resume` only its runs: another project's gate or
run is refused as one that does not exist. Run ids stay unique across the whole
store, so `atomic run` refuses an id another project has taken, saying only
that it is taken. On a local SQLite store, runs are adopted as parks are: one
recorded before atomic kept runs' projects, or under an older name of the
project's, becomes the project's, so a rename strands no run at its gate. A run
started on a shared store before atomic kept runs' projects is no project's:
none of these commands shows it or its gates, so it cannot get past a gate it
waits at; start it again as a new run with `atomic run`. A broken manifest stops
these commands too, and leaves the runs and gates where they are until it is
mended. A gate decision still comes only from a person's enrolled credential.
The caps and prices in the person's own configuration are ceilings: a project's
files, a variable and a written `budget` block may only bring a cap down to them.
The commands that show budgets and spend come with run inspection.

The v0.2 Windows AMD64 release job exercises the extracted CLI with a scripted
Codex provider. Its acceptance test requires a write in the fixture worktree
and a denied read from private Atomic state. The test selects `cmd.exe` in the
Codex shell tool. In a worktree beneath a private Windows directory, PowerShell
can start at the drive root even though Windows assigned the worktree as the
process directory. Select `cmd.exe` for commands that use relative file paths
in that layout. Standalone exec commands on Windows return an
unsupported-confinement error.

## What macOS refuses today

- **Command environment.** macOS lets processes running as the same user
  inspect another process's initial environment, so `atomic` refuses to pass
  secret variables to a confined command. An exec atom also cannot declare dynamic
  loader variables such as `DYLD_*` or `LD_*`, since the launcher starts
  before Seatbelt confines the command.
- **Declared hosts.** The per-command bridge refuses connections while a
  process in the command's group runs as a different user. A confined command
  cannot use a certificate authority from the user's keychain. Give the
  command its certificate as a file. See [network access](atom-files.md#network-access).
- **Gate commands.** On macOS, run `atomic gates approve`, `reject` or
  `answer` directly with your enrolled operator credential. The
  `atomic-admin` service is available on Linux.

The macOS execution backend samples each command's processes to enforce its
memory limit. Short-lived allocations can fall between samples. During
shutdown it can find descendants whose parents are still in its process tree.
See [exec command process limits](../development.md#exec-command-process-limits).

The `atomic` binary configures the Seatbelt launcher at startup. Programs
that embed the library can call `use_seatbelt_launcher` with the path to
that binary to repeat path checks as each command starts.

## Observability stages

The local baseline is saved run inspection and basic spans in v0.1 (M12).
Full OpenTelemetry correlation/export and the optional `atomic dev --otel` local
viewer helper belong to M44, assigned to v0.5.
Datadog and other compatible backends remain optional. See [observability](../operations/observability.md).

## Read examples by stage

Start with [the first atom](../getting-started/first-atom.md) and
[first workflow](../getting-started/first-workflow.md) for the v0.1 target. The
[CLI quickstart](../getting-started/quickstart.md) describes the interactive target.
Each larger project in the [example catalog](../examples/README.md) identifies
its intended stage and any unresolved integration contracts.

## What has been checked in this repository

The example catalog has executable checks, and the runtime and CLI have
integration and crash tests. One example's TypeScript also runs under Deno
against a local stand-in for S3. These checks do not establish live-model
quality or the integration contracts planned for later stages.

The release workflow packages Linux and macOS archives and a Windows AMD64 ZIP,
with CycloneDX SBOMs and Sigstore signatures. It smoke-tests the extracted
Windows ZIP on Windows Server 2025 before signing. See
[verifying a download](../getting-started/installation.md#verifying-a-download)
for the published artifacts.

v0.1 is the first shipped stage. Later rows identify the feature sequence; the
[release page](https://github.com/atomic-agentic/atomic/releases) identifies
which versions and artifacts are currently available.
