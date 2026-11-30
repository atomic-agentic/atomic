// An in-memory `Host` for renderer tests. It records every call, implements `propose` and `hold`
// with just enough of the effect ledger to answer `new`, `existing`, `conflict` and the `held`
// stage, and rejects every other method with `HostError("unavailable")`.

import {
  type EffectStage,
  type HoldRequest,
  type HoldResult,
  type Host,
  HostError,
  type HostMethod,
  type Json,
  type Key,
  type ProposeRequest,
  type ProposeResult,
  type ToolRef,
} from "../../host.ts";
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

export class FakeHost implements Host {
  /** Every call, in the order it was made. */
  readonly calls: RecordedCall[] = [];
  readonly #rows = new Map<string, Row>();
  readonly #failures: { method: HostMethod; error: Error }[] = [];
  #nextOperation = 1;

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

  #record(method: HostMethod, req: unknown): void {
    this.calls.push({ method, req: structuredClone(req) as Json });
    const i = this.#failures.findIndex((f) => f.method === method);
    if (i >= 0) throw this.#failures.splice(i, 1)[0].error;
  }

  propose(req: ProposeRequest): Promise<ProposeResult> {
    try {
      this.#record("propose", req);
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
      this.#record("hold", req);
    } catch (error) {
      return Promise.reject(error);
    }
    const row = this.#rows.get(keyText(req.key));
    if (row === undefined) return Promise.reject(new HostError("not-found", "no proposal under this key"));
    if (req.held && row.stage === "proposed") row.stage = "held";
    else if (!req.held && row.stage === "held") row.stage = "proposed";
    return Promise.resolve({ stage: row.stage });
  }

  #unavailable(method: HostMethod, req: unknown): Promise<never> {
    try {
      this.#record(method, req);
    } catch (error) {
      return Promise.reject(error);
    }
    return Promise.reject(new HostError("unavailable", `the fake host does not implement ${method}`));
  }

  hello = (req: Parameters<Host["hello"]>[0]) => this.#unavailable("hello", req);
  append = (req: Parameters<Host["append"]>[0]) => this.#unavailable("append", req);
  fold = (req: Parameters<Host["fold"]>[0]) => this.#unavailable("fold", req);
  snapshot = (req: Parameters<Host["snapshot"]>[0]) => this.#unavailable("snapshot", req);
  claim = (req: Parameters<Host["claim"]>[0]) => this.#unavailable("claim", req);
  heartbeat = (req: Parameters<Host["heartbeat"]>[0]) => this.#unavailable("heartbeat", req);
  close = (req: Parameters<Host["close"]>[0]) => this.#unavailable("close", req);
  read = (req: Parameters<Host["read"]>[0]) => this.#unavailable("read", req);
  ask = (req: Parameters<Host["ask"]>[0]) => this.#unavailable("ask", req);
  setTimer = (req: Parameters<Host["setTimer"]>[0]) => this.#unavailable("setTimer", req);
  readSignals = (req: Parameters<Host["readSignals"]>[0]) => this.#unavailable("readSignals", req);
  command = (req: Parameters<Host["command"]>[0]) => this.#unavailable("command", req);
  turn = (req: Parameters<Host["turn"]>[0]) => this.#unavailable("turn", req);
}

/** A key's segments after the journal, as "name", "name#id" or "name@attempt", joined by "/". */
export function keyName(key: Key): string {
  return key.slice(1).map((s) =>
    s.name + (s.id !== undefined ? `#${s.id}` : "") +
    (s.attempt !== undefined ? `@${s.attempt}` : "")
  ).join("/");
}
