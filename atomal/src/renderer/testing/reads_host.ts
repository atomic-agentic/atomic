import {
  type Host,
  HostError,
  type JournalEntry,
  type Json,
  type Key,
  type ReadRequest,
  type ReadResult,
} from "../../host.ts";
import { encodeKey } from "../../keys.ts";
import { FakeHost } from "./fake_host.ts";

// The base stubs infer Promise<never>. Use the Host signatures for the methods we implement.
type ReadMethods = "read" | "setTimer" | "readSignals";
const ReadsBase: new () => Omit<FakeHost, ReadMethods> & Pick<Host, ReadMethods> = FakeHost;

/** The read, timer and signal calls are counted by FakeHost's recorded requests. */
export class ReadsHost extends ReadsBase {
  readonly #timers = new Map<string, { fireAt: number; entry?: JournalEntry }>();
  readonly #cursors = new Map<string, number>();

  constructor(handler?: (req: ReadRequest) => ReadResult | Promise<ReadResult>) {
    super();
    this.read = async (req) => {
      this.record("read", req);
      if (!handler) throw new HostError("unavailable", "no read handler was supplied");
      return await handler(req);
    };
    this.setTimer = async (req) => {
      this.record("setTimer", req);
      const key = encodeKey(req.key);
      const timer = this.#timers.get(key);
      if (timer) return { status: "existing", fireAt: timer.fireAt };
      const fireAt = Date.now() + req.durationMs;
      this.#timers.set(key, { fireAt });
      return { status: "new", fireAt };
    };
    this.readSignals = async (req) => {
      this.record("readSignals", req);
      return { recorded: null };
    };
  }

  fire(key: Key): JournalEntry {
    const timer = this.#timers.get(encodeKey(key));
    if (!timer) throw new HostError("not-found", "no timer under this key");
    return timer.entry ??= this.hostAppend(key[0].name, {
      key,
      kind: "timer",
      payload: { fireAt: timer.fireAt },
    });
  }

  post(key: Key, channel: string, messages: Json[]): JournalEntry {
    const encoded = encodeKey(key);
    const cursor = (this.#cursors.get(encoded) ?? 0) + messages.length;
    const entry = this.hostAppend(key[0].name, {
      key,
      kind: "signal",
      payload: { channel, messages, cursor },
    });
    this.#cursors.set(encoded, cursor);
    return entry;
  }
}
