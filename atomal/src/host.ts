// The host interface: the one seam between the renderer and the host.
//
// The renderer runs React and agent code. It has no network, no file writes, no subprocesses and no
// clock it may branch on, so everything that touches the world goes through this interface: the
// journal, read connectors, requests (effects, asks, claims, timers, signals, commands) and Codex
// turns. The host owns the database, the effect ledger, the sandbox and model I/O.
//
// Two rules hold for every method, so the same interface runs in one process or over a local channel:
//
// 1. Every argument and every result is a JSON value (see `Json`): no functions, no classes, no
//    `undefined` inside arrays, no bigint, no Date. Optional fields are omitted, never `undefined`.
// 2. Every method is asynchronous and either resolves with its result or rejects with a `HostError`.
//    Expected outcomes (a busy claim, a refused effect, a duplicate append) are results, not errors.
//    Errors are for calls that must not proceed: a stale epoch, a malformed request, a host that is
//    shutting down.
//
// Who writes the journal. The renderer appends only what it computed itself: read results, state
// sets, callback deliveries, settlements, boundary errors, admissions and scope retirements. Everything that arrives
// from outside (a proposal and its outcome, an ask and its answer, a fired timer, signal messages, a
// command, a Codex turn) is appended by the host, in the same transaction as the host's own record of
// it. The renderer learns about host-written entries by calling `fold` with `after` and `waitMs`.
//
// Idempotence. Every request is keyed, and repeating a request with the same key is safe: recovery
// re-renders, the commit-phase hook runs again, and the host answers with what it already holds. A
// repeat that differs from what was recorded under that key is a conflict, never a second request.

/** Bumped when a method, an argument or a result changes shape. Checked by `hello`. */
export const HOST_PROTOCOL = 1;

// ---------------------------------------------------------------------------------------------------
// Values

export type Json = null | boolean | number | string | Json[] | { [field: string]: Json };

/** A bead id, or the id of a root run that is not a bead. Each names one journal. */
export type JournalId = string;

/** The claim epoch. It increases by one at every successful claim of a journal. */
export type Epoch = number;

/**
 * A journal sequence number, assigned by the database at the append. It increases within a journal
 * and is the order of its entries; it need not be contiguous. The first is at least 1; 0 means "none".
 */
export type Seq = number;

/** Names a worker process, for claims and for the console. */
export type WorkerId = string;

/**
 * One segment of a key: a scope, or the final name of a read, request or state entry.
 *
 * `id` distinguishes a name that occurs more than once in a scope (numbers are stringified by the
 * caller). `attempt` marks work retried on purpose; a second attempt is new work, not a replay.
 * Names beginning with `$` are reserved for the renderer (for example `$turn`, `$state`, `$settle`).
 */
export interface Segment {
  name: string;
  id?: string;
  attempt?: number;
}

/**
 * A key: the journal id as the first segment's name, then each scope above the call, then the name.
 * `key.slice(0, -1)` is the enclosing scope. The canonical string form is defined in `keys.ts`.
 */
export type Key = Segment[];

/** The outcome of a request, as `result(name)` reports it. */
export type ResultStatus = "done" | "failed" | "declined" | "timeout" | "refused" | "withdrawn" | "unknown";

/** A tool the host can dispatch an effect to, and what it is bound to (a repository, a ref, a sink). */
export interface ToolRef {
  name: string;
  binding: Json;
}

/** Caps for one declared effect, by tool name. Every field is optional; an absent field is no cap. */
export interface EffectCap {
  /** At most this many intents per bead. */
  max?: number;
  /** At most this many intents per scope inside the bead. */
  perScope?: number;
  /** At most `max` intents per subject in a sliding window, across beads. */
  perSubject?: { max: number; windowMs: number };
  /**
   * Approval thresholds on a running total of one numeric input field. A total counts every intent of
   * this tool (in the bead, or for the bead's subject within the window), plus the proposal itself. A
   * proposal that would take a total above its threshold waits at a gate for a person, whatever policy
   * says, unless `approvedBy` covers it. A proposal whose field is absent or not a nonnegative safe
   * integer is refused.
   */
  total?: {
    field: string;
    approveAbove?: number;
    perSubject?: { approveAbove: number; windowMs: number };
  };
}

/** The effects a bead may request, by tool name. A tool not listed here is refused. */
export type EffectDeclarations = Record<string, EffectCap>;

// ---------------------------------------------------------------------------------------------------
// The journal

/**
 * Kinds the renderer may append. The host refuses any other kind from `append`.
 *
 * | kind        | payload                         | uniqueness                                        |
 * | ----------- | ------------------------------- | ------------------------------------------------- |
 * | `read`      | `ReadPayload`                   | one per key; a repeat returns the first entry     |
 * | `state`     | `StatePayload`                  | none: one entry per set, applied in seq order     |
 * | `delivery`  | `DeliveryPayload`, with answers | one per `answers`; a repeat returns the first     |
 * | `settle`    | `SettlePayload`                 | one per key; a repeat returns the first entry     |
 * | `error`     | `ErrorPayload`                  | one per key; a repeat returns the first entry     |
 * | `admission` | `AdmissionPayload` or `RetirementPayload` | one per key; a repeat returns the first entry |
 *
 * "A repeat returns the first entry" means the append succeeds with `existing: true` and the entry
 * that was recorded first, whose payload may differ from the one just sent. The caller must use the
 * recorded payload. That is how a double render, or two processes racing before a reclaim settles,
 * still converge on one history.
 */
export type RendererKind = "read" | "state" | "delivery" | "settle" | "error" | "admission";

/** Kinds only the host appends. */
export type HostKind = "proposal" | "ask" | "outcome" | "timer" | "signal" | "command" | "turn";

export type EntryKind = RendererKind | HostKind;

export interface JournalEntry {
  journal: JournalId;
  seq: Seq;
  key: Key;
  kind: EntryKind;
  payload: Json;
  /** The epoch of the holder that appended it, or of the claim in force when the host appended it. */
  epoch: Epoch;
  /** For a `delivery`: the seq of the entry whose callback it records. */
  answers?: Seq;
}

/** A read result: the value the read returned. A read that threw is recorded as an `error` entry. */
export interface ReadPayload {
  value: Json;
}

/** One `useAgentState` set: the value it computed, never the function. The key's last segment is the state key. */
export interface StatePayload {
  value: Json;
}

/** What a callback did: every state set it made, in order. Replay applies these and never runs the callback. */
export interface DeliveryPayload {
  sets: { key: Key; value: Json }[];
}

/** A scope or agent settling. For a `<CodexAgent>`, `commit` is the commit recorded after its last turn. */
export interface SettlePayload {
  status: "done" | "out-of-budget" | "failed" | "cancelled";
  output: Json;
  commit?: string;
}

/** An error boundary's error state, so a recovered tree does not run the failed subtree again. */
export interface ErrorPayload {
  name: string;
  message: string;
}

/** A `<Parallel>` admitting one child. The key's last segment names the child. */
export interface AdmissionPayload {
  child: string;
}

/** A finished scope left the committed tree. Its attempt cannot be mounted again after recovery. */
export interface RetirementPayload {
  retired: true;
}

/** Host-written: an `<Effect>` was proposed. */
export interface ProposalPayload {
  tool: ToolRef;
  inputHash: string;
  /** Allocated before any send; independent of payload, delivery attempt and epoch. */
  operationId: string;
}

/** Host-written: an `<Ask>` opened a gate. */
export interface AskPayload {
  gateId: string;
  question: Json;
  to?: string;
}

/** Host-written: the outcome of an effect or an ask. `outcomeId` is what `approvedBy` names. */
export interface OutcomePayload {
  status: ResultStatus;
  outcomeId: string;
  value?: Json;
  reason?: string;
  /** For an answered ask: who answered. */
  by?: string;
}

/** Host-written: a timer set by `setTimer` fired. The key is the timer's key. */
export interface TimerPayload {
  fireAt: number;
}

/** Host-written: messages posted to a channel this scope reads. `cursor` is the position after them. */
export interface SignalPayload {
  channel: string;
  messages: Json[];
  cursor: number;
}

export type LifecycleCommand = "cancel" | "pause" | "resume" | "withdraw" | "release";

/** Host-written: a lifecycle command addressed to a scope. The key is the target scope. */
export interface CommandPayload {
  command: LifecycleCommand;
  reason?: string;
  /** "renderer" for a `<Cancel>` the agent rendered; otherwise the operator or policy that sent it. */
  from: string;
}

/** Host-written: one whole Codex turn finished, and the worktree was committed outside the sandbox. */
export interface TurnPayload {
  status: "completed" | "failed" | "interrupted";
  threadId: string;
  turnId: string;
  /** The commit the turn started from, and the commit recorded after it. */
  baseCommit: string;
  commit: string;
  /** The turn's final message. */
  output: string;
  usage: { inputTokens: number; outputTokens: number };
}

/** One entry the renderer asks to append. */
export interface AppendEntry {
  key: Key;
  kind: RendererKind;
  payload: Json;
  /** Required for, and only allowed on, a `delivery`. */
  answers?: Seq;
}

export interface AppendRequest {
  journal: JournalId;
  epoch: Epoch;
  /** Appended in one transaction, in this order, under one epoch check. Not empty. */
  entries: AppendEntry[];
}

export interface AppendResult {
  /** One per requested entry, in order. */
  entries: { entry: JournalEntry; existing: boolean }[];
}

export interface FoldRequest {
  journal: JournalId;
  /**
   * Omitted: recovery. The result starts from the latest snapshot, if any, and holds every entry after it.
   * Given: only entries with `seq > after`, and never a snapshot.
   */
  after?: Seq;
  /** With `after`: if nothing is newer yet, wait up to this long for an entry before resolving. */
  waitMs?: number;
  /** Bounded replay of canonical rows. Omit through on the first page to capture the current head. */
  page?: { through?: Seq };
}

export const MAX_FOLD_PAGE_ENTRIES = 256;

export interface FoldPage {
  /** Stable inclusive high-water mark. */
  through: Seq;
  /** Continue after this sequence. Equal to through when the range is exhausted. */
  nextAfter: Seq;
  /** Checkpoint metadata only. The page replays the retained entries, including the prefix. */
  snapshotUpTo?: Seq;
}

export interface FoldResult {
  journal: JournalId;
  /** The epoch of the claim now in force, 0 when the journal has never been claimed. */
  epoch: Epoch;
  /** The highest seq in the journal, whether or not it is in `entries`. */
  head: Seq;
  snapshot?: { upTo: Seq; state: Json };
  /** Present for bounded replay. A page never carries a snapshot body. */
  page?: FoldPage;
  /** In seq order. */
  entries: JournalEntry[];
}

export const RENDERER_CHECKPOINT_FORMAT = "atomal.entries/2";

export interface SnapshotRequest {
  journal: JournalId;
  epoch: Epoch;
  /** The folded state covers every entry up to and including this seq. */
  upTo: Seq;
  /** A renderer checkpoint sends the format marker; the host already owns its canonical prefix. */
  state: Json;
}

// ---------------------------------------------------------------------------------------------------
// Claims

export interface ClaimRequest {
  journal: JournalId;
  worker: WorkerId;
  ttlMs: number;
}

/**
 * The beads a worker could run now: every open bead nobody holds or whose lease has run out, and
 * every open bead `worker` itself holds, in one consistent read, ordered by journal id. A pool
 * renders one `<Claim>` per bead listed. Being listed is not a claim: two workers can both see a
 * bead, and only one `claim` holds it.
 */
export interface ReadyRequest {
  worker: WorkerId;
  filter?: {
    /** Only beads created with one of these types. A bead with no type never matches. */
    types?: string[];
    /** Only beads whose journal id starts with this. */
    prefix?: string;
  };
  /** Omitted or 0: answer at once. Otherwise wait up to this long for the list to be non-empty. */
  waitMs?: number;
}

export interface ReadyBead {
  journal: JournalId;
  /** The bead's `CreateBeadRequest.type`, if it has one. */
  type?: string;
  /** True when `worker` holds the bead's claim and its lease has not run out. */
  held: boolean;
  /** Set when `held`. */
  leaseUntil?: number;
}

export interface ReadyResult {
  beads: ReadyBead[];
}

export type ClaimResult =
  /** Claimed, under a new epoch. Recovery and reclaim are the same act: fold, then render once. */
  | { status: "held"; epoch: Epoch; leaseUntil: number }
  /** Someone else's lease has not expired. */
  | { status: "busy"; holder: WorkerId; leaseUntil: number }
  /** The journal reached a final state; nothing resumes it. */
  | { status: "closed" };

export interface HeartbeatRequest {
  journal: JournalId;
  epoch: Epoch;
  ttlMs: number;
}

export interface HeartbeatResult {
  leaseUntil: number;
}

export interface CloseRequest {
  journal: JournalId;
  epoch: Epoch;
  /** `done` with the child's `<Result>`, or `failed` on an uncaught error. */
  status: "done" | "failed";
  result: Json;
}

// ---------------------------------------------------------------------------------------------------
// Reads

/**
 * A read connector call. Connectors can only read: files are read, `shell` runs in a read-only
 * sandbox with the worktree mounted read-only, `query` runs under a read-only role, `http` sends only
 * GET and HEAD. Reads are not journaled by the host: the renderer appends the result it settles on
 * (for `step`, the result of the whole function, which may make several connector calls).
 */
export type ReadRequest =
  & { journal: JournalId }
  & (
    | { connector: "files"; paths: string[]; worktree?: string }
    | { connector: "shell"; args: string[]; worktree?: string; timeoutMs?: number }
    | { connector: "query"; name: string; params: Json }
    | { connector: "http"; method: "GET" | "HEAD"; url: string; headers?: Record<string, string> }
    /** A named read the host provides, such as `git.diff` or `git.treeHash`. */
    | { connector: "named"; name: string; args: Json }
  );

export type ReadResult =
  | { connector: "files"; files: { path: string; content: string | null }[] }
  | { connector: "shell"; code: number; stdout: string; stderr: string }
  | { connector: "query"; rows: Json[] }
  | { connector: "http"; status: number; headers: Record<string, string>; body: string }
  | { connector: "named"; value: Json };

// ---------------------------------------------------------------------------------------------------
// Requests

/** Where an effect stands in the ledger. */
export type EffectStage =
  | "proposed"
  | "gated"
  | "intent"
  | "dispatched"
  | "held"
  | "done"
  | "failed"
  | "refused"
  | "withdrawn"
  | "unknown";

export interface ProposeRequest {
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  tool: ToolRef;
  /** The host hashes the canonical form of this value; the renderer does not send a hash. */
  input: Json;
  /** `"always"` opens a gate even when policy would not. */
  approval?: "always";
  /** The `outcomeId` of an answered `<Ask about>` that covered this same tool, binding and input. */
  approvedBy?: string;
}

export type ProposeResult =
  /** First proposal under this key, or a repeat of the same one. The outcome arrives as an `outcome` entry. */
  | { status: "new" | "existing"; stage: EffectStage; operationId: string; gateId?: string }
  /** The key was proposed before with a different tool, binding or input. Nothing was recorded. */
  | { status: "conflict"; recorded: { tool: ToolRef; inputHash: string }; inputHash: string };

/**
 * The element of a proposed request left the committed tree (`held: true`), or came back (`false`).
 * A held request that has not reached its intent is not sent. Hiding is not removal: the renderer
 * calls this on removal only, never on hide.
 */
export interface HoldRequest {
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  held: boolean;
}

export interface HoldResult {
  stage: EffectStage;
}

export interface AskRequest {
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  question: Json;
  /** Who may answer: a role or a person. Omitted: any signed-in operator. */
  to?: string;
  /** A timeout is an outcome (`timeout`), not a failure. */
  timeoutMs?: number;
  /** The effect this answer will approve, so a later `approvedBy` binds to the same tool, binding and input. */
  about?: { tool: ToolRef; input: Json };
}

export type AskResult =
  | { status: "new" | "existing"; gateId: string }
  | { status: "conflict"; gateId: string };

export interface TimerRequest {
  journal: JournalId;
  epoch: Epoch;
  key: Key;
  /** Measured on the host's clock from the first call. A repeat under the same key keeps the first fireAt. */
  durationMs: number;
}

export interface TimerResult {
  status: "new" | "existing";
  /** Host clock, milliseconds since the epoch. Informational: render must not branch on it. */
  fireAt: number;
}

export interface SignalRequest {
  journal: JournalId;
  epoch: Epoch;
  /** The reading scope, then a final segment naming the channel. */
  key: Key;
  /** A fixed string; never built from untrusted content. */
  channel: string;
}

export interface SignalResult {
  /**
   * The `signal` entry this call recorded for messages posted since the scope's cursor, if there were
   * any. Registering is idempotent: after the first call, the host records later messages for this
   * scope as they are posted, and they arrive through `fold`.
   */
  recorded: JournalEntry | null;
}

export interface CommandRequest {
  journal: JournalId;
  epoch: Epoch;
  /** The scope the command is addressed to. */
  key: Key;
  command: LifecycleCommand;
  reason?: string;
}

export interface CommandResult {
  entry: JournalEntry;
  existing: boolean;
}

// ---------------------------------------------------------------------------------------------------
// Codex turns

/** The fixed part of a `<CodexAgent>`: set when its thread starts and never changed after. */
export interface CodexAgentSpec {
  model: string;
  /** A worktree name inside the bead; the host maps it to a path the bead owns. */
  worktree: string;
  sandbox: "workspace-write" | "read-only";
  /** Stable content and trusted Session content, serialized. Fixed once the thread starts. */
  instructions: string;
  /** Hosts the turn may reach. Empty: network off. */
  allowHosts?: string[];
}

export interface TurnRequest {
  journal: JournalId;
  epoch: Epoch;
  /** The agent's scope, then `{ name: "$turn", id: String(turnNumber) }`. */
  key: Key;
  agent: CodexAgentSpec;
  /** This turn's input: untrusted Session content on the first turn, then only what is new. */
  input: string;
  /**
   * The last recorded turn of this agent, from the folded journal. Omitted: the first turn, on a new
   * thread. Given: the host forks the thread at `turnId` and resets the worktree to `commit` before the
   * turn starts, so a retried or reclaimed turn sees no partial transcript and no partial edits.
   */
  after?: { threadId: string; turnId: string; commit: string };
  /** Token reservation taken before the turn starts. */
  reserveTokens?: number;
}

export type TurnResult =
  /** The turn is running, or already finished; its `turn` entry arrives through `fold`. */
  | { status: "started" | "existing" }
  /** The bead's own budget cap was reached. The bead is parked; only a person or policy can raise it. */
  | { status: "parked"; reason: string }
  /** No turn was admitted. The sequence names an effective pause on the agent or an ancestor. */
  | { status: "paused"; commandSeq: Seq }
  /** No turn was admitted. A cancellation on the agent or an ancestor prevents this request permanently. */
  | { status: "cancelled" };

// ---------------------------------------------------------------------------------------------------
// The interface

export interface HelloRequest {
  protocol: number;
  worker: WorkerId;
}

export interface HelloResult {
  protocol: number;
  /** Which host this is, for the record: for example "reference-sqlite" or "atomic". */
  host: string;
}

/** What the renderer may ask of the host. Every call that changes anything carries the caller's epoch. */
export interface Host {
  /** Agree on the protocol. Rejects with `protocol` if the host does not speak `protocol`. */
  hello(req: HelloRequest): Promise<HelloResult>;

  // The journal
  append(req: AppendRequest): Promise<AppendResult>;
  fold(req: FoldRequest): Promise<FoldResult>;
  snapshot(req: SnapshotRequest): Promise<void>;

  // Claims
  ready(req: ReadyRequest): Promise<ReadyResult>;
  claim(req: ClaimRequest): Promise<ClaimResult>;
  heartbeat(req: HeartbeatRequest): Promise<HeartbeatResult>;
  close(req: CloseRequest): Promise<void>;

  // Reads
  read(req: ReadRequest): Promise<ReadResult>;

  // Requests, issued from the commit phase only
  propose(req: ProposeRequest): Promise<ProposeResult>;
  hold(req: HoldRequest): Promise<HoldResult>;
  ask(req: AskRequest): Promise<AskResult>;
  setTimer(req: TimerRequest): Promise<TimerResult>;
  readSignals(req: SignalRequest): Promise<SignalResult>;
  command(req: CommandRequest): Promise<CommandResult>;

  // Model steps
  turn(req: TurnRequest): Promise<TurnResult>;
}

export type HostMethod = keyof Host;

// ---------------------------------------------------------------------------------------------------
// Errors

export type HostErrorCode =
  /** The caller's epoch is not the journal's current epoch. Nothing was recorded. */
  | "stale-epoch"
  /** The journal or the referenced entry does not exist. */
  | "not-found"
  /** The request is malformed: a host-only kind, a missing `answers`, an empty key, a bad segment. */
  | "invalid"
  /** The protocol versions do not match. */
  | "protocol"
  /** The host cannot serve the call now (shutting down, or the method is not implemented by this host). */
  | "unavailable"
  /** A connector refused or failed the read; `message` says why. */
  | "read-failed";

/** The wire form of an error. */
export interface HostFailure {
  code: HostErrorCode;
  message: string;
}

export class HostError extends Error implements HostFailure {
  constructor(readonly code: HostErrorCode, message: string) {
    super(message);
    this.name = "HostError";
  }
}

// ---------------------------------------------------------------------------------------------------
// The local channel
//
// Over a channel, each call is one request message and one reply, matched by `id`. The transport
// (stdio lines, a socket, a message port) is the channel's business; these are the messages.

export type HostCall = {
  [M in HostMethod]: { id: number; method: M; params: Parameters<Host[M]>[0] };
}[HostMethod];

export type HostReply =
  | { id: number; result: Json | null }
  | { id: number; error: HostFailure };

// ---------------------------------------------------------------------------------------------------
// The operator side, for tests and the CLI
//
// Not part of what the renderer may call. Tests use it to stand in for people, triggers and the
// clock, so the same tests run against every host.

export interface CreateBeadRequest {
  journal: JournalId;
  effects: EffectDeclarations;
  /** What kind of work the bead is, for `ready` filters (a pool that runs only some agents). */
  type?: string;
  /** Set by the dispatcher from the verified trigger; used by `perSubject` caps. */
  subject?: string;
  /** The bead's own token cap. Omitted: none. */
  budgetTokens?: number;
  /** The code version the bead is pinned to. */
  version?: string;
}

export interface AnswerRequest {
  gateId: string;
  status: "done" | "declined";
  value?: Json;
  by: string;
}

export interface PostRequest {
  channel: string;
  message: Json;
  /** Who posted: checked against who the channel accepts. */
  from: string;
}

export interface OperatorCommandRequest {
  journal: JournalId;
  key: Key;
  command: LifecycleCommand;
  reason?: string;
  from: string;
}

/** One effect ledger row, for assertions. */
export interface LedgerRow {
  journal: JournalId;
  key: Key;
  tool: ToolRef;
  inputHash: string;
  operationId: string;
  stage: EffectStage;
}

export interface Operator {
  createBead(req: CreateBeadRequest): Promise<void>;
  answer(req: AnswerRequest): Promise<void>;
  post(req: PostRequest): Promise<void>;
  command(req: OperatorCommandRequest): Promise<CommandResult>;
  ledger(journal: JournalId): Promise<LedgerRow[]>;
}

/**
 * A tool the host dispatches effects to. The spike's fake sink implements this and counts deliveries
 * by `operationId`.
 */
export interface EffectTool {
  name: string;
  /** True when the tool deduplicates sends by `operationId`, so a resend under the same id is safe. */
  dedupesById: boolean;
  send(operationId: string, binding: Json, input: Json): Promise<Json>;
  /** A reconciliation read: did a send under this id take effect? `found: false` is not proof. */
  reconcile?(operationId: string, binding: Json): Promise<{ found: boolean; value?: Json }>;
}
