// An in-memory `Host` for renderer tests. It records every call and implements:
//
// - `propose` and `hold`, with just enough of the effect ledger to answer `new`, `existing`,
//   `conflict` and the `held` stage; a new proposal also appends a host-written `proposal` entry;
// - `append` and `fold`, with the uniqueness rules of `host.ts` (one `read`, `settle`, `error` or
//   `admission` per key; one `delivery` per `answers`; any number of `state` entries), the epoch
//   check, and `waitMs` long-polling;
// - `hostAppend`, the test's stand-in for whatever the host writes from outside (an outcome, a fired
//   timer, a signal, a command, a turn).
//
// Every other method rejects with `HostError("unavailable")`. A test that needs one subclasses
// `FakeHost` and assigns the method (they are instance properties), calling `record` first.
//
// Journals need no setup: each starts empty at epoch 1. Call `shutdown()` at the end of a test that
// long-polled, so no timer outlives it.

import {
  type AppendRequest,
  type AppendResult,
  type EffectStage,
  type EntryKind,
  type Epoch,
  type FoldRequest,
  type FoldResult,
  type HoldRequest,
  type HoldResult,
  type Host,
  HostError,
  type HostMethod,
  type JournalEntry,
  type JournalId,
  type Json,
  type Key,
  type ProposeRequest,
  type ProposeResult,
  type Seq,
  type ToolRef,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { canonical, keyText } from "../host_config.ts";

export interface RecordedCall {
  method: HostMethod;
  req: Json;
}

interface Row {
  tool: ToolRef;
  inputHash: string;
  operationId: string;
  stage: EffectStage;
}

interface Journal {
  epoch: Epoch;
  entries: JournalEntry[];
  /** Folds waiting for an entry after their cursor. */
  waiting: Set<() => void>;
}

const RENDERER_KINDS = new Set<EntryKind>(["read", "state", "delivery", "settle", "error", "admission"]);
const ONE_PER_KEY = new Set<EntryKind>(["read", "settle", "error", "admission"]);

export class FakeHost implements Host {
  /** Every call, in the order it was made. */
  readonly calls: RecordedCall[] = [];
  readonly #rows = new Map<string, Row>();
  readonly #failures: { method: HostMethod; error: Error }[] = [];
  readonly #journals = new Map<JournalId, Journal>();
  #nextOperation = 1;
  #nextSeq = 1;
  #shut = false;

  /** The next call to `method` rejects with `error`. */
  failNext(method: HostMethod, error: Error = new HostError("unavailable", "injected failure")): void {
    this.#failures.push({ method, error });
  }

  /** The requests of every call to `method`, in order. */
  requests<M extends HostMethod>(method: M): Parameters<Host[M]>[0][] {
    return this.calls.filter((c) => c.method === method).map((c) => c.req as Parameters<Host[M]>[0]);
  }

  /** The key of every call to `method`, as `name` strings joined by "/" (journal omitted). */
  keys(method: "propose" | "hold"): string[] {
    return this.requests(method).map((r) => keyName(r.key));
  }

  /** Each `hold` call as "name:held" or "name:back". */
  holds(): string[] {
    return this.requests("hold").map((r) => `${keyName(r.key)}:${r.held ? "held" : "back"}`);
  }

  /** The ledger stage recorded for a key, if it was proposed. */
  stage(key: Key): EffectStage | undefined {
    return this.#rows.get(keyText(key))?.stage;
  }

  /**
   * Records a call and throws an injected failure if one is queued for `method`. Subclasses that
   * implement a method call this first, inside a try, and reject with what it throws.
   */
  record(method: HostMethod, req: unknown): void {
    this.calls.push({ method, req: structuredClone(req) as Json });
    const i = this.#failures.findIndex((f) => f.method === method);
    if (i >= 0) throw this.#failures.splice(i, 1)[0].error;
  }

  /** Records the call, then rejects with `unavailable`. */
  unavailable(method: HostMethod, req: unknown): Promise<never> {
    try {
      this.record(method, req);
    } catch (error) {
      return Promise.reject(error);
    }
    return Promise.reject(new HostError("unavailable", `the fake host does not implement ${method}`));
  }

  // -------------------------------------------------------------------------------------------------
  // The journal

  #journal(id: JournalId): Journal {
    let j = this.#journals.get(id);
    if (!j) {
      j = { epoch: 1, entries: [], waiting: new Set() };
      this.#journals.set(id, j);
    }
    return j;
  }

  /** The epoch of the claim in force on a journal (1 until set). */
  epochOf(journal: JournalId): Epoch {
    return this.#journal(journal).epoch;
  }

  /** Stands in for a reclaim: later calls under the old epoch are refused with `stale-epoch`. */
  setEpoch(journal: JournalId, epoch: Epoch): void {
    this.#journal(journal).epoch = epoch;
  }

  /** Every entry of a journal, in seq order. */
  journalEntries(journal: JournalId): readonly JournalEntry[] {
    return this.#journal(journal).entries;
  }

  #push(journal: JournalId, entry: Omit<JournalEntry, "seq" | "journal">): JournalEntry {
    const j = this.#journal(journal);
    const recorded: JournalEntry = { journal, seq: this.#nextSeq++, ...structuredClone(entry) };
    j.entries.push(recorded);
    for (const wake of [...j.waiting]) wake();
    return recorded;
  }

  /** Appends an entry as the host would, from outside the renderer. Any kind. Not a recorded call. */
  hostAppend(
    journal: JournalId,
    entry: { key: Key; kind: EntryKind; payload: Json; answers?: Seq; epoch?: Epoch },
  ): JournalEntry {
    const { epoch, ...rest } = entry;
    return this.#push(journal, { ...rest, epoch: epoch ?? this.#journal(journal).epoch });
  }

  append(req: AppendRequest): Promise<AppendResult> {
    try {
      this.record("append", req);
      const j = this.#journal(req.journal);
      if (req.epoch !== j.epoch) {
        throw new HostError("stale-epoch", `epoch ${req.epoch} is not ${j.epoch} on ${req.journal}`);
      }
      if (req.entries.length === 0) throw new HostError("invalid", "an append needs at least one entry");
      // Checked in full before anything is written, so a bad entry leaves the journal unchanged.
      for (const e of req.entries) {
        encodeKey(e.key);
        if (!RENDERER_KINDS.has(e.kind)) {
          throw new HostError("invalid", `the renderer may not append ${e.kind}`);
        }
        if (e.kind === "delivery") {
          if (e.answers === undefined) throw new HostError("invalid", "a delivery must specify answers");
          if (!j.entries.some((x) => x.seq === e.answers)) {
            throw new HostError("not-found", `delivery answers ${e.answers}, which is not in ${req.journal}`);
          }
        } else if (e.answers !== undefined) {
          throw new HostError("invalid", "only a delivery may specify answers");
        }
      }
      const out: AppendResult["entries"] = [];
      for (const e of req.entries) {
        const existing = e.kind === "delivery"
          ? j.entries.find((x) => x.kind === "delivery" && x.answers === e.answers)
          : ONE_PER_KEY.has(e.kind)
          ? j.entries.find((x) => x.kind === e.kind && encodeKey(x.key) === encodeKey(e.key))
          : undefined;
        if (existing) {
          out.push({ entry: structuredClone(existing), existing: true });
          continue;
        }
        const entry = this.#push(req.journal, {
          key: e.key,
          kind: e.kind,
          payload: e.payload,
          epoch: req.epoch,
          ...(e.answers === undefined ? {} : { answers: e.answers }),
        });
        out.push({ entry: structuredClone(entry), existing: false });
      }
      return Promise.resolve({ entries: out });
    } catch (error) {
      return Promise.reject(error);
    }
  }

  async fold(req: FoldRequest): Promise<FoldResult> {
    this.record("fold", req);
    const j = this.#journal(req.journal);
    const after = req.after ?? 0;
    const newer = () => j.entries.filter((e) => e.seq > after);
    if (req.after !== undefined && req.waitMs !== undefined && req.waitMs > 0 && newer().length === 0) {
      await this.#wait(j, req.waitMs);
    }
    const head = j.entries.length === 0 ? 0 : j.entries[j.entries.length - 1].seq;
    return { journal: req.journal, epoch: j.epoch, head, entries: structuredClone(newer()) };
  }

  #wait(j: Journal, ms: number): Promise<void> {
    if (this.#shut) return Promise.resolve();
    return new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(timer);
        j.waiting.delete(done);
        resolve();
      };
      const timer = setTimeout(done, ms);
      j.waiting.add(done);
    });
  }

  /** Ends every pending long-poll now, and makes later ones return at once. */
  shutdown(): void {
    this.#shut = true;
    for (const j of this.#journals.values()) for (const wake of [...j.waiting]) wake();
  }

  // -------------------------------------------------------------------------------------------------
  // Effects

  propose(req: ProposeRequest): Promise<ProposeResult> {
    try {
      this.record("propose", req);
    } catch (error) {
      return Promise.reject(error);
    }
    const k = keyText(req.key);
    const inputHash = canonical(req.input);
    const row = this.#rows.get(k);
    if (row === undefined) {
      const created: Row = {
        tool: structuredClone(req.tool),
        inputHash,
        operationId: `op-${this.#nextOperation++}`,
        stage: "proposed",
      };
      this.#rows.set(k, created);
      this.hostAppend(req.journal, {
        key: req.key,
        kind: "proposal",
        payload: { tool: created.tool as unknown as Json, inputHash, operationId: created.operationId },
        epoch: req.epoch,
      });
      return Promise.resolve({ status: "new", stage: created.stage, operationId: created.operationId });
    }
    if (
      canonical(row.tool as unknown as Json) !== canonical(req.tool as unknown as Json) ||
      row.inputHash !== inputHash
    ) {
      return Promise.resolve({
        status: "conflict",
        recorded: { tool: row.tool, inputHash: row.inputHash },
        inputHash,
      });
    }
    return Promise.resolve({ status: "existing", stage: row.stage, operationId: row.operationId });
  }

  hold(req: HoldRequest): Promise<HoldResult> {
    try {
      this.record("hold", req);
    } catch (error) {
      return Promise.reject(error);
    }
    const row = this.#rows.get(keyText(req.key));
    if (row === undefined) return Promise.reject(new HostError("not-found", "no proposal under this key"));
    if (req.held && row.stage === "proposed") row.stage = "held";
    else if (!req.held && row.stage === "held") row.stage = "proposed";
    return Promise.resolve({ stage: row.stage });
  }

  hello = (req: Parameters<Host["hello"]>[0]) => this.unavailable("hello", req);
  snapshot = (req: Parameters<Host["snapshot"]>[0]) => this.unavailable("snapshot", req);
  ready = (req: Parameters<Host["ready"]>[0]) => this.unavailable("ready", req);
  claim = (req: Parameters<Host["claim"]>[0]) => this.unavailable("claim", req);
  heartbeat = (req: Parameters<Host["heartbeat"]>[0]) => this.unavailable("heartbeat", req);
  close = (req: Parameters<Host["close"]>[0]) => this.unavailable("close", req);
  read = (req: Parameters<Host["read"]>[0]) => this.unavailable("read", req);
  ask = (req: Parameters<Host["ask"]>[0]) => this.unavailable("ask", req);
  setTimer = (req: Parameters<Host["setTimer"]>[0]) => this.unavailable("setTimer", req);
  readSignals = (req: Parameters<Host["readSignals"]>[0]) => this.unavailable("readSignals", req);
  command = (req: Parameters<Host["command"]>[0]) => this.unavailable("command", req);
  turn = (req: Parameters<Host["turn"]>[0]) => this.unavailable("turn", req);
}

/** A key's segments after the journal, as "name", "name#id" or "name@attempt", joined by "/". */
export function keyName(key: Key): string {
  return key.slice(1).map((s) =>
    s.name + (s.id !== undefined ? `#${s.id}` : "") +
    (s.attempt !== undefined ? `@${s.attempt}` : "")
  ).join("/");
}
