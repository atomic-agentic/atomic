import {
  type Host,
  HostError,
  type Key,
  type TurnPayload,
  type TurnRequest,
  type TurnResult,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { FakeHost } from "./fake_host.ts";

export interface ScriptedTurn {
  status: TurnPayload["status"];
  output: string;
  commit: string;
  usage?: TurnPayload["usage"];
  /** Simulate an interruption after producing partial output and edits. */
  killedMidway?: boolean;
  /** How long the turn runs before its entry is recorded. Default 5 ms. */
  delayMs?: number;
}

// FakeHost infers Promise<never> for its rejecting turn stub. Widen it to the host method's type.
const TurnHost: new () => Omit<FakeHost, "turn"> & Pick<Host, "turn"> = FakeHost;

/** Consumes one script step per new attempt. `requests("turn")` includes each request's anchor. */
export class ScriptedTurns extends TurnHost {
  readonly discardedPartialWork: Key[] = [];
  readonly #started = new Set<string>();
  readonly #timers = new Set<ReturnType<typeof setTimeout>>();

  constructor(readonly script: readonly ScriptedTurn[], readonly baseCommit: string) {
    super();
  }

  override turn = async (req: TurnRequest): Promise<TurnResult> => {
    this.record("turn", req);
    const { journal, epoch, after } = req;
    const key = structuredClone(req.key);
    const slot = JSON.stringify([journal, encodeKey(key)]);
    if (this.#started.has(slot)) return { status: "existing" };

    const index = this.#started.size;
    const step = this.script[index];
    if (!step) throw new HostError("unavailable", `No scripted turn at position ${index + 1}`);
    const baseCommit = after?.commit ?? this.baseCommit;
    const killed = step.killedMidway === true;
    const payload = {
      status: killed ? "interrupted" : step.status,
      threadId: `thread-${index + 1}`,
      turnId: `turn-${index + 1}`,
      baseCommit,
      commit: killed ? baseCommit : step.commit,
      output: killed ? "" : step.output,
      usage: { ...(step.usage ?? { inputTokens: 0, outputTokens: 0 }) },
    } satisfies TurnPayload;

    this.#started.add(slot);
    const timer = setTimeout(() => {
      this.#timers.delete(timer);
      if (killed) this.discardedPartialWork.push(key);
      this.hostAppend(journal, { key, kind: "turn", payload, epoch });
    }, step.delayMs ?? 5);
    this.#timers.add(timer);
    return { status: "started" };
  };

  override shutdown = (): void => {
    for (const timer of this.#timers) clearTimeout(timer);
    this.#timers.clear();
    super.shutdown();
  };
}
