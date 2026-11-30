import { use } from "react";
import type {
  AppendEntry,
  ErrorPayload,
  JournalEntry,
  Json,
  Key,
  OutcomePayload,
  ReadPayload,
  ReadRequest,
  ReadResult,
  ResultStatus,
  SignalPayload,
} from "../host.ts";
import { checkAuthorName } from "../keys.ts";
import { canonical } from "./host_config.ts";
import { readCache } from "./read_cache.ts";
import { currentRuntime, currentScope, journalVersion, namedKey, type Runtime } from "./runtime.ts";

type DistributiveOmit<T, K extends PropertyKey> = T extends unknown ? Omit<T, K> : never;

export interface ReadOpts {
  id?: string | number;
  attempt?: number;
}

export interface StepContext {
  read(req: DistributiveOmit<ReadRequest, "journal">): Promise<ReadResult>;
}

const reads = readCache<JournalEntry>();
const timers = readCache<JournalEntry>();
const signals = readCache<void>();

function authorKey(name: string, opts?: ReadOpts): Key {
  checkAuthorName(name);
  return namedKey(currentScope(), name, opts);
}

function replay(runtime: Runtime, key: Key, entry: JournalEntry): JournalEntry | Promise<JournalEntry> {
  const pause = runtime.chaos.beforeRead?.(key);
  return pause === undefined ? entry : pause.then(() => entry);
}

async function recordRead<T extends Json>(
  runtime: Runtime,
  key: Key,
  fn: (ctx: StepContext) => Promise<T>,
): Promise<JournalEntry> {
  let entry: AppendEntry;
  try {
    const value = await fn({ read: (req) => runtime.host.read({ ...req, journal: runtime.journal }) });
    entry = { key, kind: "read", payload: { value } };
  } catch (thrown) {
    const error = thrown instanceof Error ? thrown : new Error(String(thrown));
    entry = { key, kind: "error", payload: { name: error.name, message: error.message } };
  }
  const [recorded] = await runtime.store.append([entry]);
  return recorded;
}

/** Read the world once for this key and replay the journaled result on later renders. */
export function step<T extends Json>(name: string, fn: (ctx: StepContext) => Promise<T>, opts?: ReadOpts): T {
  const runtime = currentRuntime();
  const key = authorKey(name, opts);
  const entry = use(reads(runtime, key, () => {
    const read = runtime.store.first(key, "read");
    const error = runtime.store.first(key, "error");
    // The journal indexes each kind independently. On recovery use the earlier entry if both exist.
    if (error && (!read || error.seq < read.seq)) return error;
    if (read) return replay(runtime, key, read);
    return Promise.resolve().then(() => recordRead(runtime, key, fn));
  }));
  if (entry.kind === "error") {
    const { name, message } = entry.payload as unknown as ErrorPayload;
    throw Object.assign(new Error(message), { name });
  }
  return (entry.payload as unknown as ReadPayload).value as T;
}

/** A synchronous FNV-1a hash of the canonical JSON bytes. */
function argumentId(args: Json): string {
  let hash = 0x811c9dc5;
  for (const byte of new TextEncoder().encode(canonical(args))) {
    hash = Math.imul(hash ^ byte, 0x01000193);
  }
  return (hash >>> 0).toString(16).padStart(8, "0");
}

export function files(
  paths: string[],
  { name, id, attempt }: ReadOpts & { name?: string } = {},
): { path: string; content: string | null }[] {
  const req = { connector: "files" as const, paths: [...paths] };
  return step(name ?? "files", async (ctx) => {
    const result = await ctx.read(req);
    if (result.connector !== "files") throw new Error(`files read returned ${result.connector}`);
    return result.files;
  }, { id: id ?? (name === undefined ? argumentId(req) : undefined), attempt });
}

export function shell(
  args: string[],
  { name, id, attempt, timeoutMs }: ReadOpts & { name?: string; timeoutMs?: number } = {},
): { code: number; stdout: string; stderr: string } {
  const req = {
    connector: "shell" as const,
    args: [...args],
    ...(timeoutMs === undefined ? {} : { timeoutMs }),
  };
  return step(name ?? "shell", async (ctx) => {
    const result = await ctx.read(req);
    if (result.connector !== "shell") throw new Error(`shell read returned ${result.connector}`);
    const { code, stdout, stderr } = result;
    return { code, stdout, stderr };
  }, { id: id ?? (name === undefined ? argumentId(req) : undefined), attempt });
}

/** Arm a host timer from render and wait for the entry that records its firing. */
export function sleep(name: string, durationMs: number, opts?: { attempt?: number }): void {
  const runtime = currentRuntime();
  const key = authorKey(name, opts);
  use(timers(runtime, key, () => {
    const fired = runtime.store.first(key, "timer");
    if (fired) return replay(runtime, key, fired);
    return runtime.host.setTimer({ journal: runtime.journal, epoch: runtime.epoch, key, durationMs })
      .then(() => runtime.store.waitFor(key, "timer"));
  }));
}

/** Register the scope's channel and read all messages folded into its journal. */
export function signal(channel: string): Json[] {
  const runtime = currentRuntime();
  const key = authorKey(channel);
  journalVersion();
  const registration = signals(runtime, key, async () => {
    await runtime.host.readSignals({ journal: runtime.journal, epoch: runtime.epoch, key, channel });
  });
  if (registration.status === "rejected") throw registration.reason;
  return runtime.store.entries(key, "signal").flatMap((entry) =>
    (entry.payload as unknown as SignalPayload).messages
  );
}

/** Read an outcome from the journal and subscribe to updates without suspending. */
export function result(
  name: string,
  opts?: ReadOpts,
): { status: ResultStatus; value?: Json; id: string } | undefined {
  const runtime = currentRuntime();
  const key = authorKey(name, opts);
  journalVersion();
  const entry = runtime.store.first(key, "outcome");
  if (!entry) return undefined;
  const { status, value, outcomeId } = entry.payload as unknown as OutcomePayload;
  return { status, ...(value === undefined ? {} : { value }), id: outcomeId };
}
