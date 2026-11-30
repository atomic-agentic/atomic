// One test host for the examples, built on `RequestsHost` (asks, holds, commands) and `FakeHost`
// (the journal, proposals), with what an example run needs on top:
//
// - `turn`: scripted per worktree. Each new attempt takes the next step of its worktree's script,
//   so two agents running side by side get the same turns whatever order they ask in. A turn starts
//   from the worktree reset to its checkpoint (`after.commit`, or the base), applies the step's
//   edits to the fake repository and commits them. A step can wait for a named gate to open, and a
//   cancel command aborts every turn running under the cancelled scope (recorded as `interrupted`,
//   with the worktree reset).
// - `read`: `files` and `shell` against the fake repository, in a worktree or on main, and the named
//   read `workspace.packages`.
// - `propose`: a proposal for a known tool is dispatched once to a fake sink, a few milliseconds
//   later and never while held, and its outcome is recorded. The sink counts deliveries by
//   operation id.
// - `readSignals` and `post`: channels with declared posters, a reader registered per scope key, and
//   one `signal` entry per post for each reader.

import {
  HostError,
  type Json,
  type Key,
  type ProposeRequest,
  type ProposeResult,
  type ReadRequest,
  type ReadResult,
  type SignalRequest,
  type SignalResult,
  type TurnPayload,
  type TurnRequest,
  type TurnResult,
} from "../../host.ts";
import { encodeKey, keyEquals } from "../../keys.ts";
import { FakeGit } from "./fake_git.ts";
import { RequestsHost } from "./requests_host.ts";

export interface ScriptedEdit {
  /** The turn's final message. */
  output: string;
  /** Files to write (`null` deletes) in the agent's worktree before the turn's commit. */
  edits?: Record<string, string | null>;
  /** Wait until `open(gate)` before finishing. A gate nobody opens holds the turn until a cancel. */
  gate?: string;
  /** After the gate. Default 5 ms. */
  delayMs?: number;
  usage?: TurnPayload["usage"];
}

export interface ExampleHostOptions {
  git: FakeGit;
  /** Turn scripts by worktree name. */
  turns: Record<string, ScriptedEdit[]>;
  /** Who may post to each channel. A channel not listed takes no posts. */
  channels?: Record<string, string[]>;
  /** Called when a new turn attempt starts, after the worktree is reset. */
  onTurn?: (req: TurnRequest, host: ExampleHost) => void;
}

interface Running {
  req: TurnRequest;
  worktree: string;
  baseCommit: string;
  index: number;
  done: boolean;
}

interface Channel {
  posters: string[];
  messages: Json[];
  readers: Map<string, { journal: string; key: Key }>;
}

function startsWith(key: Key, prefix: Key): boolean {
  return key.length >= prefix.length && keyEquals(key.slice(0, prefix.length), prefix);
}

export class ExampleHost extends RequestsHost {
  readonly git: FakeGit;
  /** Deliveries per operation id, and the worktree each merge delivery carried. */
  readonly sink = { deliveries: new Map<string, number>(), merged: [] as string[] };
  readonly #options: ExampleHostOptions;
  readonly #started = new Set<string>();
  readonly #attempts = new Map<string, number>();
  readonly #running = new Map<string, Running>();
  readonly #gates = new Map<string, { open: boolean; waiters: (() => void)[] }>();
  readonly #timers = new Set<ReturnType<typeof setTimeout>>();
  readonly #pending = new Map<string, { req: ProposeRequest; operationId: string }>();
  readonly #channels = new Map<string, Channel>();
  #shut = false;

  constructor(options: ExampleHostOptions) {
    super();
    this.#options = options;
    this.git = options.git;
    const command = this.command;
    this.command = async (req) => {
      const result = await command(req);
      if (!result.existing && req.command === "cancel") this.#interrupt(req.key);
      return result;
    };
  }

  #later(fn: () => void, ms: number): void {
    if (this.#shut) return;
    const timer = setTimeout(() => {
      this.#timers.delete(timer);
      if (!this.#shut) fn();
    }, ms);
    this.#timers.add(timer);
  }

  override shutdown = (): void => {
    this.#shut = true;
    for (const timer of this.#timers) clearTimeout(timer);
    this.#timers.clear();
    super.shutdown();
  };

  // -------------------------------------------------------------------------------------------------
  // Turns

  /** Opens a gate that scripted turns wait on. */
  open(gate: string): void {
    const g = this.#gate(gate);
    g.open = true;
    for (const wake of g.waiters.splice(0)) wake();
  }

  #gate(name: string): { open: boolean; waiters: (() => void)[] } {
    let gate = this.#gates.get(name);
    if (gate === undefined) {
      gate = { open: false, waiters: [] };
      this.#gates.set(name, gate);
    }
    return gate;
  }

  override turn = (req: TurnRequest): Promise<TurnResult> => {
    try {
      this.record("turn", req);
    } catch (error) {
      return Promise.reject(error);
    }
    const slot = JSON.stringify([req.journal, encodeKey(req.key)]);
    if (this.#started.has(slot)) return Promise.resolve({ status: "existing" });
    const worktree = req.agent.worktree;
    const index = this.#attempts.get(worktree) ?? 0;
    const step = this.#options.turns[worktree]?.[index];
    if (step === undefined) {
      return Promise.reject(new HostError("unavailable", `no scripted turn ${index + 1} for ${worktree}`));
    }
    this.#started.add(slot);
    this.#attempts.set(worktree, index + 1);
    // A retried or later turn starts from its checkpoint: no partial edits survive.
    const baseCommit = req.after?.commit ?? this.git.base;
    this.git.checkout(worktree, baseCommit);
    const run: Running = { req: structuredClone(req), worktree, baseCommit, index, done: false };
    this.#running.set(slot, run);
    this.#options.onTurn?.(req, this);
    const finish = () => this.#later(() => this.#finish(run, "completed", step), step.delayMs ?? 5);
    if (step.gate === undefined) finish();
    else {
      const gate = this.#gate(step.gate);
      if (gate.open) finish();
      else gate.waiters.push(finish);
    }
    return Promise.resolve({ status: "started" });
  };

  #finish(run: Running, status: TurnPayload["status"], step?: ScriptedEdit): void {
    if (run.done) return;
    run.done = true;
    this.#running.delete(JSON.stringify([run.req.journal, encodeKey(run.req.key)]));
    let commit = run.baseCommit;
    let output = "";
    if (status === "completed" && step !== undefined) {
      commit = this.git.commit(run.worktree, step.edits ?? {});
      output = step.output;
    } else {
      this.git.checkout(run.worktree, run.baseCommit);
    }
    const payload: TurnPayload = {
      status,
      threadId: `thread-${run.worktree}`,
      turnId: `${run.worktree}-${run.index + 1}`,
      baseCommit: run.baseCommit,
      commit,
      output,
      usage: { ...(step?.usage ?? { inputTokens: 0, outputTokens: 0 }) },
    };
    this.hostAppend(run.req.journal, { key: run.req.key, kind: "turn", payload: { ...payload } });
  }

  /** A cancel aborts every turn running under the cancelled scope. */
  #interrupt(scope: Key): void {
    for (const run of [...this.#running.values()]) {
      if (startsWith(run.req.key, scope)) this.#finish(run, "interrupted");
    }
  }

  // -------------------------------------------------------------------------------------------------
  // Reads

  override read = (req: ReadRequest): Promise<ReadResult> => {
    try {
      this.record("read", req);
      switch (req.connector) {
        case "files": {
          const files = this.git.files(this.git.head(req.worktree));
          return Promise.resolve({
            connector: "files",
            files: req.paths.map((path) => ({ path, content: files[path] ?? null })),
          });
        }
        case "shell":
          return Promise.resolve({ connector: "shell", ...this.git.shell(req.args, req.worktree) });
        case "named":
          if (req.name === "workspace.packages") {
            return Promise.resolve({ connector: "named", value: this.git.workspace() });
          }
          throw new HostError("read-failed", `no named read ${req.name}`);
        default:
          throw new HostError("read-failed", `the example host has no ${req.connector} connector`);
      }
    } catch (error) {
      return Promise.reject(error);
    }
  };

  // -------------------------------------------------------------------------------------------------
  // Effects

  override propose(req: ProposeRequest): Promise<ProposeResult> {
    return super.propose(req).then((result) => {
      if (result.status === "new") {
        this.#pending.set(encodeKey(req.key), { req: structuredClone(req), operationId: result.operationId });
        this.#later(() => this.#dispatch(encodeKey(req.key)), 5);
      }
      return result;
    });
  }

  override async hold(req: Parameters<RequestsHost["hold"]>[0]): ReturnType<RequestsHost["hold"]> {
    const result = await super.hold(req);
    if (!req.held) this.#later(() => this.#dispatch(encodeKey(req.key)), 1);
    return result;
  }

  #dispatch(text: string): void {
    const pending = this.#pending.get(text);
    if (pending === undefined || this.stage(pending.req.key) === "held") return;
    this.#pending.delete(text);
    const { req, operationId } = pending;
    this.sink.deliveries.set(operationId, (this.sink.deliveries.get(operationId) ?? 0) + 1);
    let outcome: Json;
    if (req.tool.name === "git.merge") {
      const worktree = (req.input as { worktree: string }).worktree;
      this.sink.merged.push(worktree);
      outcome = {
        status: "done",
        outcomeId: `outcome-${operationId}`,
        value: { commit: this.git.merge(worktree) },
      };
    } else {
      outcome = {
        status: "refused",
        outcomeId: `outcome-${operationId}`,
        reason: `no tool ${req.tool.name}`,
      };
    }
    this.hostAppend(req.journal, { key: req.key, kind: "outcome", payload: outcome });
  }

  // -------------------------------------------------------------------------------------------------
  // Signals

  #channel(name: string): Channel {
    let channel = this.#channels.get(name);
    if (channel === undefined) {
      channel = { posters: this.#options.channels?.[name] ?? [], messages: [], readers: new Map() };
      this.#channels.set(name, channel);
    }
    return channel;
  }

  override readSignals = (req: SignalRequest): Promise<SignalResult> => {
    try {
      this.record("readSignals", req);
      if (req.epoch !== this.epochOf(req.journal)) {
        throw new HostError("stale-epoch", `epoch ${req.epoch} is not current on ${req.journal}`);
      }
      const channel = this.#channel(req.channel);
      const text = encodeKey(req.key);
      if (channel.readers.has(text)) return Promise.resolve({ recorded: null });
      channel.readers.set(text, { journal: req.journal, key: structuredClone(req.key) });
      if (channel.messages.length === 0) return Promise.resolve({ recorded: null });
      const recorded = this.hostAppend(req.journal, {
        key: req.key,
        kind: "signal",
        payload: {
          channel: req.channel,
          messages: structuredClone(channel.messages),
          cursor: channel.messages.length,
        },
      });
      return Promise.resolve({ recorded });
    } catch (error) {
      return Promise.reject(error);
    }
  };

  /** Posts one message to a channel, as `from`. Each registered reader gets one `signal` entry. */
  post(channel: string, message: Json, from: string): void {
    const c = this.#channel(channel);
    if (!c.posters.includes(from)) throw new HostError("invalid", `${from} may not post to ${channel}`);
    c.messages.push(structuredClone(message));
    for (const reader of c.readers.values()) {
      this.hostAppend(reader.journal, {
        key: reader.key,
        kind: "signal",
        payload: { channel, messages: [structuredClone(message)], cursor: c.messages.length },
      });
    }
  }
}
