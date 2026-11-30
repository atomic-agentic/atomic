// The seam inside the reference host: a core (the journal and claims, in `sqlite_host.ts`) and feature
// modules (effects and asks, timers, signals, commands), each in its own file, sharing one SQLite
// connection through a `HostContext`. A module adds its own tables and serves some of the `Host` and
// `Operator` methods; a method no module serves rejects with `unavailable`.

import type { DatabaseSync } from "node:sqlite";
import type {
  CommandRequest,
  CommandResult,
  CreateBeadRequest,
  EffectTool,
  Epoch,
  Host,
  HostKind,
  JournalEntry,
  JournalId,
  Json,
  Key,
  Operator,
  OperatorCommandRequest,
  ToolRef,
  WorkerId,
} from "../host.ts";

/** What policy says about a proposed effect. `undefined` (or a throw) means approval is required. */
export type PolicyVerdict = "allow" | "ask" | undefined;

export interface PolicyRequest {
  journal: JournalId;
  key: Key;
  tool: ToolRef;
  input: Json;
}

export interface ReferenceHostOptions {
  /** The SQLite file. Several processes may open the same file. */
  path: string;
  /** The host clock, in milliseconds since the epoch. Tests inject a fake. Default `Date.now`. */
  now?: () => number;
  /** SQLite WAL sync mode. Defaults to `normal`, which preserves commits across process crashes. */
  synchronous?: "normal" | "full";
  /** SQLite lock wait in milliseconds. Defaults to 5,000. Zero makes a single acquisition attempt. */
  busyTimeoutMs?: number;
  /** The tools effects can be dispatched to. A proposal naming a tool not listed here is refused. */
  tools?: EffectTool[];
  /** Whether a proposed effect needs a person's approval. Omitted: every effect is allowed. */
  policy?: (req: PolicyRequest) => PolicyVerdict;
  /** Who may post to each signal channel. A channel not listed here refuses every post. */
  channels?: Record<string, { from: string[] }>;
  /** How long a held request waits before the host withdraws it. Default one day. */
  holdWithdrawMs?: number;
  /**
   * Test hook, called with the name of each named point the host passes (for example
   * `effect:after-intent`). A test worker kills itself here to crash at an exact boundary.
   */
  failpoint?: (name: string) => void;
}

/** One journal's row, as modules see it. */
export interface JournalState {
  id: JournalId;
  /** The epoch of the claim in force; 0 before the first claim. */
  epoch: Epoch;
  holder: WorkerId | null;
  leaseUntil: number | null;
  status: "open" | "closed";
  /** What the bead was created with: declared effects, subject, budget, version. */
  bead: CreateBeadRequest;
}

export interface HostContext {
  readonly db: DatabaseSync;
  readonly options: Readonly<ReferenceHostOptions>;
  /** Unique per `openReferenceHost` call, so a module can tell its own in-flight work from another process's. */
  readonly instance: string;
  now(): number;
  /**
   * Runs `op` in `BEGIN IMMEDIATE ... COMMIT`. A throw rolls back.
   * Use `{ durable: true }` to commit at FULL before acting on the outside world (such as an effect's
   * dispatch claim) or acknowledging an operator write (`answer`, `post`, operator `command`).
   */
  write<T>(op: () => T, options?: { durable?: boolean }): T;
  /** Runs `op` in a read transaction, so it sees one consistent snapshot. */
  read<T>(op: () => T): T;
  /** The journal's row. Rejects with `not-found` if there is none. */
  journal(id: JournalId): JournalState;
  /** Throws `stale-epoch` unless `epoch` is the journal's current epoch and the journal is open. */
  checkEpoch(journal: JournalState, epoch: Epoch): void;
  /** The stored form of a key; throws `invalid` for a bad key or one that does not start with `journal`. */
  encodeKey(key: Key, journal: JournalId): string;
  decodeKey(stored: string): Key;
  /**
   * Appends a host-written entry under the journal's current epoch. Call only inside `write`, in the
   * same transaction as the module's own record of what happened. Host entries are appended even to
   * a closed journal. Uniqueness for host kinds is the module's business.
   */
  appendHostEntry(journal: JournalId, entry: { key: Key; kind: HostKind; payload: Json }): JournalEntry;
  /** Calls `options.failpoint`, if set. */
  failpoint(name: string): void;
}

/** Every method the reference host serves. `command` takes both the renderer's and the operator's form. */
export type ReferenceHostMethods =
  & Omit<Host, "command">
  & Omit<Operator, "command">
  & { command(req: CommandRequest | OperatorCommandRequest): Promise<CommandResult> };

export interface HostModule {
  name: string;
  /** SQL run once at open, in the schema transaction. Use `CREATE ... IF NOT EXISTS` only. */
  schema?: string;
  /** Called once per `openReferenceHost`; per-host state (in-flight dispatches) lives in the instance. */
  open(ctx: HostContext): ModuleInstance;
}

export interface ModuleInstance {
  /** The methods this module serves. Two modules serving one method is an error at open. */
  methods: Partial<ReferenceHostMethods>;
  /**
   * Host-side work that is due at `ctx.now()`: fire timers, time out asks, deliver signal messages,
   * dispatch or resolve effects. Runs from `ReferenceHost.tick()`, which `fold` calls before each read.
   */
  tick?(): void | Promise<void>;
  /** Resolves when this module's background work (in-flight dispatches) has finished. */
  drain?(): Promise<void>;
}
