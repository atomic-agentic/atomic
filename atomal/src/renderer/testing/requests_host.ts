import {
  type AskRequest,
  type AskResult,
  type CommandRequest,
  type CommandResult,
  type HoldRequest,
  type HoldResult,
  type Host,
  HostError,
  type JournalEntry,
  type Key,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { canonical } from "../host_config.ts";
import { FakeHost } from "./fake_host.ts";

// The unavailable stubs infer Promise<never>. Widen their types to the Host interface for overrides.
const BaseHost: new () => Omit<FakeHost, keyof Host> & Host = FakeHost;

export class RequestsHost extends BaseHost {
  readonly #asks = new Map<string, { question: string; gateId: string; held: boolean }>();
  readonly #commands = new Map<string, JournalEntry>();

  override ask = async (req: AskRequest): Promise<AskResult> => {
    this.record("ask", req);
    this.#checkEpoch(req.journal, req.epoch);
    const key = encodeKey(req.key);
    const question = canonical(req.question);
    const previous = this.#asks.get(key);
    if (previous) {
      return { status: question === previous.question ? "existing" : "conflict", gateId: previous.gateId };
    }
    const gateId = `gate-${this.#asks.size + 1}`;
    this.hostAppend(req.journal, {
      key: req.key,
      kind: "ask",
      payload: { gateId, question: req.question, ...(req.to === undefined ? {} : { to: req.to }) },
      epoch: req.epoch,
    });
    this.#asks.set(key, { question, gateId, held: false });
    return { status: "new", gateId };
  };

  override async hold(req: HoldRequest): Promise<HoldResult> {
    const ask = this.#asks.get(encodeKey(req.key));
    if (!ask) return await super.hold(req);
    this.record("hold", req);
    this.#checkEpoch(req.journal, req.epoch);
    ask.held = req.held;
    return { stage: ask.held ? "held" : "gated" };
  }

  askHeld(key: Key): boolean | undefined {
    return this.#asks.get(encodeKey(key))?.held;
  }

  override command = async (req: CommandRequest): Promise<CommandResult> => {
    this.record("command", req);
    this.#checkEpoch(req.journal, req.epoch);
    const key = JSON.stringify([encodeKey(req.key), req.command]);
    const previous = this.#commands.get(key);
    if (previous) return { entry: previous, existing: true };
    const entry = this.hostAppend(req.journal, {
      key: req.key,
      kind: "command",
      payload: {
        command: req.command,
        from: "renderer",
        ...(req.reason === undefined ? {} : { reason: req.reason }),
      },
      epoch: req.epoch,
    });
    this.#commands.set(key, entry);
    return { entry, existing: false };
  };

  #checkEpoch(journal: string, epoch: number): void {
    const current = this.epochOf(journal);
    if (epoch !== current) {
      throw new HostError("stale-epoch", `epoch ${epoch} is not ${current} on ${journal}`);
    }
  }
}
