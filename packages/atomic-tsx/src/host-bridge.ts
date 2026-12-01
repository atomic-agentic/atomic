// Optimal binding bridge between Atomic TSX Runtime and underlying Atomic 0.4.
//
// All three transports implement the exact same `Host` contract (`protocol.ts`):
//   1. `NativeHostClient`  -> `@atomic/native` (napi-rs in-process binding to `crates/atomic-host`)
//   2. `IpcHostClient`     -> framed NDJSON over UDS / stdio to `atomic serve` (`crates/atomic-host/src/ipc.rs`)
//   3. `LocalDurableHost`  -> embedded SQLite / memory host + Lite HTTP client for zero-build local dev & tests

import process from "node:process";
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { Readable, Writable } from "node:stream";
import { DatabaseSync } from "node:sqlite";
import {
  type AppendEntry,
  encodeKey,
  type Epoch,
  type Host,
  HostError,
  type HostEvent,
  type HostRpcCall,
  type HostRpcMethod,
  type HostRpcReply,
  type JournalEntry,
  type JournalId,
  type Json,
  type Seq,
  type TurnPayload,
  type TurnRequest,
  type TurnResult,
} from "./protocol.ts";
import { type LiteEndpoint, resolveEndpoint, runLiteTurn } from "./lite-engine.ts";

// ---------------------------------------------------------------------------------------------------
// 1. N-API Binding Client (`@atomic/native` -> `crates/atomic-napi` -> `crates/atomic-host`)

/** Shape exported by `crates/atomic-napi/src/lib.rs`. */
export interface NativeHostBinding {
  call(method: string, paramsJson: string, callId?: string): Promise<string>;
  cancel(callId: string): boolean;
  subscribe(callback: (eventJson: string) => void): number | (() => void) | void;
  unsubscribe?(id: number): boolean;
  close(): Promise<void>;
}

export class NativeHostClient implements Host {
  readonly transport = "napi" as const;
  readonly #listeners = new Map<JournalId, Set<(event: HostEvent) => void>>();
  readonly #unsubNative?: () => void;

  constructor(private readonly native: NativeHostBinding) {
    const sub = native.subscribe((raw) => {
      try {
        const event = JSON.parse(raw) as HostEvent;
        this.#listeners.get(event.journal)?.forEach((fn) => fn(event));
      } catch {
        // Ignore malformed diagnostic events.
      }
    });
    if (typeof sub === "function") {
      this.#unsubNative = sub;
    } else if (typeof sub === "number" && typeof native.unsubscribe === "function") {
      this.#unsubNative = () => {
        native.unsubscribe?.(sub);
      };
    }
  }

  async #invoke<T>(method: HostRpcMethod, params: unknown, signal?: AbortSignal): Promise<T> {
    signal?.throwIfAborted();
    const callId = signal ? crypto.randomUUID() : undefined;
    const onAbort = callId ? () => { this.native.cancel(callId); } : undefined;
    if (signal && onAbort) signal.addEventListener("abort", onAbort, { once: true });
    try {
      const raw = await this.native.call(method, JSON.stringify(params), callId);
      const reply = JSON.parse(raw) as { result?: T; error?: { code: string; message: string } };
      if (reply.error) {
        throw new HostError(reply.error.code as HostError["code"], reply.error.message);
      }
      return reply.result as T;
    } finally {
      if (signal && onAbort) signal.removeEventListener("abort", onAbort);
    }
  }

  hello(req: { protocol: number; worker: string }) {
    return this.#invoke<{ protocol: number; host: string }>("hello", req);
  }
  createJournal(req: { journal: JournalId; durable?: boolean }) {
    return this.#invoke<void>("createJournal", req);
  }
  claim(req: { journal: JournalId; worker: string; ttlMs: number }) {
    return this.#invoke<{ status: "held"; epoch: Epoch } | { status: "busy" }>("claim", req);
  }
  append(req: { journal: JournalId; epoch: Epoch; entries: AppendEntry[] }) {
    return this.#invoke<{ entries: { entry: JournalEntry; existing: boolean }[] }>("append", req);
  }
  fold(req: { journal: JournalId; epoch: Epoch; after?: Seq }) {
    return this.#invoke<{ journal: JournalId; epoch: Epoch; head: Seq; entries: JournalEntry[] }>("fold", req);
  }
  turn(req: TurnRequest, signal?: AbortSignal) {
    return this.#invoke<TurnResult>("turn", req, signal);
  }
  async cancel(callId: string) {
    this.native.cancel(callId);
  }
  close(req: { journal: JournalId; epoch: Epoch; status: "done" | "failed"; result: Json }) {
    return this.#invoke<void>("close", req);
  }
  subscribe(journal: JournalId, listener: (event: HostEvent) => void): () => void {
    let set = this.#listeners.get(journal);
    if (!set) {
      set = new Set();
      this.#listeners.set(journal, set);
    }
    set.add(listener);
    return () => {
      set!.delete(listener);
      if (set!.size === 0) this.#listeners.delete(journal);
    };
  }
  async shutdown() {
    this.#unsubNative?.();
    await this.native.close();
  }
}

// ---------------------------------------------------------------------------------------------------
// 2. Framed NDJSON IPC Transport (UDS / stdio / stream -> `crates/atomic-host/src/ipc.rs`)

export class IpcHostClient implements Host {
  readonly transport = "ipc" as const;
  readonly #writer: WritableStreamDefaultWriter<Uint8Array>;
  readonly #encoder = new TextEncoder();
  readonly #pending = new Map<number, { resolve: (v: Json) => void; reject: (e: Error) => void }>();
  readonly #listeners = new Map<JournalId, Set<(event: HostEvent) => void>>();
  #nextId = 1;
  #closed = false;

  constructor(readable: ReadableStream<Uint8Array>, writable: WritableStream<Uint8Array>) {
    this.#writer = writable.getWriter();
    void this.#readLoop(readable);
  }

  async #readLoop(readable: ReadableStream<Uint8Array>) {
    const reader = readable.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let newline: number;
        while ((newline = buffer.indexOf("\n")) !== -1) {
          const line = buffer.slice(0, newline).trim();
          buffer = buffer.slice(newline + 1);
          if (!line) continue;
          const msg = JSON.parse(line) as HostRpcReply;
          if ("event" in msg) {
            this.#listeners.get(msg.event.journal)?.forEach((fn) => fn(msg.event));
            continue;
          }
          const waiter = this.#pending.get(msg.id);
          if (!waiter) continue;
          this.#pending.delete(msg.id);
          if ("error" in msg) {
            waiter.reject(new HostError(msg.error.code, msg.error.message));
          } else {
            waiter.resolve(msg.result);
          }
        }
      }
    } catch (error) {
      this.#failAll(new HostError("protocol", String(error)));
    } finally {
      reader.releaseLock();
      this.#failAll(new HostError("unavailable", "Host IPC channel closed"));
    }
  }

  #failAll(error: HostError) {
    this.#closed = true;
    for (const waiter of this.#pending.values()) waiter.reject(error);
    this.#pending.clear();
  }

  async #rpc<T>(method: HostRpcMethod, params: Json, signal?: AbortSignal): Promise<T> {
    if (this.#closed) throw new HostError("unavailable", "Host IPC channel is closed");
    signal?.throwIfAborted();
    const id = this.#nextId++;
    const callId = signal ? crypto.randomUUID() : undefined;
    const wireParams = callId && typeof params === "object" && params !== null && !Array.isArray(params)
      ? { ...params, callId }
      : params;
    const frame: HostRpcCall = { id, method, params: wireParams };
    const promise = new Promise<Json>((resolve, reject) => {
      this.#pending.set(id, { resolve, reject });
    });
    const onAbort = callId
      ? () => {
        void this.cancel(callId).catch(() => {});
      }
      : undefined;
    if (signal && onAbort) signal.addEventListener("abort", onAbort, { once: true });
    try {
      await this.#writer.write(this.#encoder.encode(JSON.stringify(frame) + "\n"));
      return (await promise) as T;
    } finally {
      if (signal && onAbort) signal.removeEventListener("abort", onAbort);
    }
  }

  hello(req: { protocol: number; worker: string }) {
    return this.#rpc<{ protocol: number; host: string }>("hello", req as unknown as Json);
  }
  createJournal(req: { journal: JournalId; durable?: boolean }) {
    return this.#rpc<void>("createJournal", req as unknown as Json);
  }
  claim(req: { journal: JournalId; worker: string; ttlMs: number }) {
    return this.#rpc<{ status: "held"; epoch: Epoch } | { status: "busy" }>("claim", req as unknown as Json);
  }
  append(req: { journal: JournalId; epoch: Epoch; entries: AppendEntry[] }) {
    return this.#rpc<{ entries: { entry: JournalEntry; existing: boolean }[] }>("append", req as unknown as Json);
  }
  fold(req: { journal: JournalId; epoch: Epoch; after?: Seq }) {
    return this.#rpc<{ journal: JournalId; epoch: Epoch; head: Seq; entries: JournalEntry[] }>(
      "fold",
      req as unknown as Json,
    );
  }
  turn(req: TurnRequest, signal?: AbortSignal) {
    return this.#rpc<TurnResult>("turn", req as unknown as Json, signal);
  }
  async cancel(callId: string) {
    await this.#rpc<void>("cancel", { callId });
  }
  close(req: { journal: JournalId; epoch: Epoch; status: "done" | "failed"; result: Json }) {
    return this.#rpc<void>("close", req as unknown as Json);
  }
  subscribe(journal: JournalId, listener: (event: HostEvent) => void): () => void {
    let set = this.#listeners.get(journal);
    if (!set) {
      set = new Set();
      this.#listeners.set(journal, set);
    }
    set.add(listener);
    return () => {
      set!.delete(listener);
      if (set!.size === 0) this.#listeners.delete(journal);
    };
  }
  async shutdown() {
    this.#closed = true;
    await this.#writer.close().catch(() => {});
  }
}

export interface SpawnedRustHost {
  host: IpcHostClient;
  pid: number;
  stderr: () => string;
  kill(signal?: NodeJS.Signals): Promise<void>;
  shutdown(): Promise<void>;
}

/**
 * Spawns the compiled Rust `atomic-host-ipc` binary (backed by real `atomic-durable::Durare`)
 * and connects an `IpcHostClient` over its stdio NDJSON pipe.
 */
export function spawnAtomicHost(options: {
  binaryPath: string;
  dbPath: string;
  env?: Record<string, string>;
}): SpawnedRustHost {
  const child = spawn(options.binaryPath, ["--db", options.dbPath], {
    stdio: ["pipe", "pipe", "pipe"],
    env: { ...process.env, ...options.env },
  });
  let stderrText = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk: string) => {
    stderrText += chunk;
  });

  const readable = Readable.toWeb(child.stdout) as unknown as ReadableStream<Uint8Array>;
  const writable = Writable.toWeb(child.stdin) as unknown as WritableStream<Uint8Array>;
  const host = new IpcHostClient(readable, writable);

  const exited = new Promise<void>((resolve) => {
    child.once("exit", () => resolve());
  });

  return {
    host,
    pid: child.pid ?? 0,
    stderr: () => stderrText,
    async kill(signal: NodeJS.Signals = "SIGKILL") {
      child.kill(signal);
      await exited;
    },
    async shutdown() {
      await host.shutdown();
      await exited;
    },
  };
}

/** Serves any `Host` implementation over a framed NDJSON stream pair (mirrors `crates/atomic-host/src/ipc.rs`). */
export function serveHostOverStream(
  host: Host,
  readable: ReadableStream<Uint8Array>,
  writable: WritableStream<Uint8Array>,
): Promise<void> {
  const writer = writable.getWriter();
  const encoder = new TextEncoder();
  const send = (msg: HostRpcReply) => writer.write(encoder.encode(JSON.stringify(msg) + "\n"));
  const inFlight = new Map<string, AbortController>();
  const unsubs: (() => void)[] = [];
  const subscribedJournals = new Set<JournalId>();

  const ensureSubscribed = (journal: JournalId) => {
    if (!host.subscribe || subscribedJournals.has(journal)) return;
    subscribedJournals.add(journal);
    unsubs.push(host.subscribe(journal, (event) => { void send({ event }).catch(() => {}); }));
  };

  return (async () => {
    const reader = readable.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        let newline: number;
        while ((newline = buffer.indexOf("\n")) !== -1) {
          const line = buffer.slice(0, newline).trim();
          buffer = buffer.slice(newline + 1);
          if (!line) continue;
          const call = JSON.parse(line) as HostRpcCall;
          void handleCall(call);
        }
      }
    } finally {
      reader.releaseLock();
      for (const unsub of unsubs) unsub();
      for (const ctrl of inFlight.values()) ctrl.abort(new HostError("unavailable", "Client disconnected"));
      await writer.close().catch(() => {});
    }
  })();

  async function handleCall(call: HostRpcCall) {
    try {
      const p = call.params as Record<string, unknown>;
      if (typeof p?.journal === "string") ensureSubscribed(p.journal);

      if (call.method === "cancel") {
        const callId = String(p.callId ?? "");
        inFlight.get(callId)?.abort(new HostError("cancelled", "Cancelled by caller"));
        await host.cancel?.(callId);
        await send({ id: call.id, result: null });
        return;
      }

      if (call.method === "turn") {
        const callId = typeof p.callId === "string" ? p.callId : undefined;
        const ctrl = callId ? new AbortController() : undefined;
        if (callId && ctrl) inFlight.set(callId, ctrl);
        try {
          const result = await host.turn(p as unknown as TurnRequest, ctrl?.signal);
          await send({ id: call.id, result: result as unknown as Json });
        } finally {
          if (callId) inFlight.delete(callId);
        }
        return;
      }

      const fn = host[call.method] as (arg: unknown) => Promise<unknown>;
      const result = await fn.call(host, p);
      await send({ id: call.id, result: (result ?? null) as Json });
    } catch (error) {
      const code = error instanceof HostError ? error.code : "unavailable";
      const message = error instanceof Error ? error.message : String(error);
      await send({ id: call.id, error: { code, message } }).catch(() => {});
    }
  }
}

// ---------------------------------------------------------------------------------------------------
// 3. Embedded LocalDurableHost (SQLite journal + Lite engine, mirrors `crates/atomic-host`)

export interface LocalHostOptions {
  /** SQLite path (e.g. `.atomic/journals.db`), or `:memory:` for ephemeral/test runs. */
  dbPath?: string;
  /** Override model endpoint (otherwise resolved from ATOMIC_MODEL_BASE_URL / ATOMIC_MODEL). */
  endpoint?: Partial<LiteEndpoint>;
}

export class LocalDurableHost implements Host {
  readonly transport = "local" as const;
  readonly #db: DatabaseSync;
  readonly #endpoint?: Partial<LiteEndpoint>;
  readonly #listeners = new Map<JournalId, Set<(event: HostEvent) => void>>();
  readonly #inFlight = new Map<string, AbortController>();

  constructor(options: LocalHostOptions = {}) {
    const path = options.dbPath ?? ":memory:";
    this.#db = new DatabaseSync(path);
    this.#endpoint = options.endpoint;
    this.#db.exec(`
      PRAGMA busy_timeout = 5000;
      ${path !== ":memory:" ? "PRAGMA journal_mode = WAL;" : ""}
      CREATE TABLE IF NOT EXISTS journals (
        journal TEXT PRIMARY KEY,
        epoch INTEGER NOT NULL DEFAULT 0,
        status TEXT NOT NULL DEFAULT 'open',
        result TEXT
      );
      CREATE TABLE IF NOT EXISTS entries (
        seq INTEGER PRIMARY KEY AUTOINCREMENT,
        journal TEXT NOT NULL,
        epoch INTEGER NOT NULL,
        key_text TEXT NOT NULL,
        key_json TEXT NOT NULL,
        kind TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        answers INTEGER
      );
      CREATE UNIQUE INDEX IF NOT EXISTS entries_dedupe
        ON entries(journal, key_text, kind)
        WHERE kind IN ('read', 'settle', 'turn', 'admission');
    `);
  }

  #emit(event: HostEvent) {
    this.#listeners.get(event.journal)?.forEach((fn) => fn(event));
  }

  #assertEpoch(journal: JournalId, epoch: Epoch) {
    const row = this.#db
      .prepare("SELECT epoch FROM journals WHERE journal = ?")
      .get(journal) as { epoch: number } | undefined;
    if (!row) throw new HostError("not-found", `Journal ${journal} does not exist`);
    if (row.epoch !== epoch) {
      throw new HostError("stale-epoch", `Stale epoch ${epoch} for journal ${journal} (current: ${row.epoch})`);
    }
  }

  #rowToEntry(row: Record<string, unknown>): JournalEntry {
    const entry: JournalEntry = {
      seq: Number(row.seq),
      journal: String(row.journal),
      epoch: Number(row.epoch),
      key: JSON.parse(String(row.key_json)),
      kind: String(row.kind) as JournalEntry["kind"],
      payload: JSON.parse(String(row.payload_json)),
    };
    if (row.answers !== null && row.answers !== undefined) {
      entry.answers = Number(row.answers);
    }
    return entry;
  }

  async hello(req: { protocol: number; worker: string }) {
    return { protocol: req.protocol, host: "atomic-local-sqlite" };
  }

  async createJournal(req: { journal: JournalId; durable?: boolean }) {
    this.#db
      .prepare("INSERT OR IGNORE INTO journals (journal, epoch, status) VALUES (?, 0, 'open')")
      .run(req.journal);
  }

  async claim(req: { journal: JournalId; worker: string; ttlMs: number }) {
    const row = this.#db
      .prepare("SELECT epoch FROM journals WHERE journal = ?")
      .get(req.journal) as { epoch: number } | undefined;
    if (!row) throw new HostError("not-found", `Journal ${req.journal} does not exist`);
    const nextEpoch = row.epoch + 1;
    this.#db.prepare("UPDATE journals SET epoch = ? WHERE journal = ?").run(nextEpoch, req.journal);
    return { status: "held" as const, epoch: nextEpoch };
  }

  async append(req: { journal: JournalId; epoch: Epoch; entries: AppendEntry[] }) {
    this.#assertEpoch(req.journal, req.epoch);
    const results: { entry: JournalEntry; existing: boolean }[] = [];
    const findExisting = this.#db.prepare(
      "SELECT * FROM entries WHERE journal = ? AND key_text = ? AND kind = ? ORDER BY seq ASC LIMIT 1",
    );
    const insert = this.#db.prepare(
      "INSERT INTO entries (journal, epoch, key_text, key_json, kind, payload_json, answers) VALUES (?, ?, ?, ?, ?, ?, ?)",
    );
    const bySeq = this.#db.prepare("SELECT * FROM entries WHERE seq = ?");

    for (const item of req.entries) {
      const keyText = encodeKey(item.key);
      const deduped = item.kind === "read" || item.kind === "settle" || item.kind === "turn" || item.kind === "admission";
      if (deduped) {
        const prev = findExisting.get(req.journal, keyText, item.kind) as Record<string, unknown> | undefined;
        if (prev) {
          results.push({ entry: this.#rowToEntry(prev), existing: true });
          continue;
        }
      }
      const info = insert.run(
        req.journal,
        req.epoch,
        keyText,
        JSON.stringify(item.key),
        item.kind,
        JSON.stringify(item.payload),
        item.answers ?? null,
      );
      const saved = bySeq.get(Number(info.lastInsertRowid)) as Record<string, unknown>;
      const entry = this.#rowToEntry(saved);
      results.push({ entry, existing: false });
      this.#emit({ type: "journal:append", journal: req.journal, seq: entry.seq });
    }
    return { entries: results };
  }

  async fold(req: { journal: JournalId; epoch: Epoch; after?: Seq }) {
    this.#assertEpoch(req.journal, req.epoch);
    const after = req.after ?? 0;
    const rows = this.#db
      .prepare("SELECT * FROM entries WHERE journal = ? AND seq > ? ORDER BY seq ASC")
      .all(req.journal, after) as Record<string, unknown>[];
    const entries = rows.map((r) => this.#rowToEntry(r));
    const headRow = this.#db
      .prepare("SELECT COALESCE(MAX(seq), 0) AS head FROM entries WHERE journal = ?")
      .get(req.journal) as { head: number };
    return { journal: req.journal, epoch: req.epoch, head: Number(headRow.head), entries };
  }

  async turn(req: TurnRequest, signal?: AbortSignal): Promise<TurnResult> {
    this.#assertEpoch(req.journal, req.epoch);
    const keyText = encodeKey(req.key);
    const existing = this.#db
      .prepare("SELECT seq FROM entries WHERE journal = ? AND key_text = ? AND kind = 'turn' LIMIT 1")
      .get(req.journal, keyText);
    if (existing) return { status: "existing" };

    if (req.agent.engine !== "lite") {
      throw new HostError(
        "unavailable",
        "Codex turns require the native Atomic host (@atomic/native or atomic serve)",
      );
    }

    const callId = req.callId ?? crypto.randomUUID();
    const ctrl = new AbortController();
    this.#inFlight.set(callId, ctrl);
    const forwardAbort = () => ctrl.abort(signal?.reason);
    if (signal) {
      if (signal.aborted) ctrl.abort(signal.reason);
      else signal.addEventListener("abort", forwardAbort, { once: true });
    }
    const turnNum = Number(req.key[req.key.length - 1]?.id ?? 1);

    this.#emit({ type: "turn:start", journal: req.journal, turn: turnNum, engine: "lite", pid: process.pid });

    try {
      const endpoint = resolveEndpoint(this.#endpoint);
      const reply = await runLiteTurn(req.agent, req.messages ?? [], endpoint, ctrl.signal);
      ctrl.signal.throwIfAborted();

      const payload: TurnPayload = {
        status: "completed",
        output: reply.output,
        ...(reply.toolCalls.length > 0 ? { toolCalls: reply.toolCalls } : {}),
        usage: reply.usage,
        threadId: reply.threadId,
        turnId: reply.turnId,
        engine: "lite",
        pid: process.pid,
      };
      await this.append({
        journal: req.journal,
        epoch: req.epoch,
        entries: [{ key: req.key, kind: "turn", payload: payload as unknown as Record<string, Json> }],
      });
      this.#emit({
        type: "turn:done",
        journal: req.journal,
        turn: turnNum,
        engine: "lite",
        usage: reply.usage,
        pid: process.pid,
      });
      return { status: "started" };
    } catch (error) {
      if (ctrl.signal.aborted) {
        throw new HostError("cancelled", String(ctrl.signal.reason ?? "Turn cancelled"));
      }
      throw error;
    } finally {
      if (signal) signal.removeEventListener("abort", forwardAbort);
      this.#inFlight.delete(callId);
    }
  }

  async cancel(callId: string) {
    this.#inFlight.get(callId)?.abort(new HostError("cancelled", "Cancelled by caller"));
  }

  async close(req: { journal: JournalId; epoch: Epoch; status: "done" | "failed"; result: Json }) {
    this.#assertEpoch(req.journal, req.epoch);
    this.#db
      .prepare("UPDATE journals SET status = ?, result = ? WHERE journal = ?")
      .run(req.status, JSON.stringify(req.result), req.journal);
  }

  subscribe(journal: JournalId, listener: (event: HostEvent) => void): () => void {
    let set = this.#listeners.get(journal);
    if (!set) {
      set = new Set();
      this.#listeners.set(journal, set);
    }
    set.add(listener);
    return () => {
      set!.delete(listener);
      if (set!.size === 0) this.#listeners.delete(journal);
    };
  }

  async shutdown() {
    for (const ctrl of this.#inFlight.values()) ctrl.abort();
    this.#db.close();
  }
}

// ---------------------------------------------------------------------------------------------------
// Process-scoped Host Resolution (persists across Next.js dev HMR via globalThis)

const GLOBAL_HOST_KEY = Symbol.for("atomic.tsx.defaultHost");

/**
 * Returns the process-wide optimal Atomic Host:
 *   1. Explicit host override if provided
 *   2. `@atomic/native` N-API addon (in-process Rust `crates/atomic-host`) if installed
 *   3. Embedded `LocalDurableHost` (SQLite at `ATOMIC_JOURNAL_DB` or `:memory:`)
 */
export async function resolveDefaultHost(options?: LocalHostOptions): Promise<Host> {
  const g = globalThis as Record<symbol, Host | undefined>;
  if (!options && g[GLOBAL_HOST_KEY]) return g[GLOBAL_HOST_KEY]!;

  if (!options && process.env.ATOMIC_NATIVE_ADDON) {
    const req = createRequire(import.meta.url);
    const nativeMod = req(process.env.ATOMIC_NATIVE_ADDON) as {
      AtomicHost: new (config?: { dbPath?: string; baseUrl?: string; model?: string }) => NativeHostBinding;
    };
    const host = new NativeHostClient(new nativeMod.AtomicHost({ dbPath: process.env.ATOMIC_JOURNAL_DB }));
    g[GLOBAL_HOST_KEY] = host;
    return host;
  }

  if (!options && process.env.ATOMIC_HOST_BIN) {
    const spawned = spawnAtomicHost({
      binaryPath: process.env.ATOMIC_HOST_BIN,
      dbPath: process.env.ATOMIC_JOURNAL_DB ?? ".atomic/durare.sqlite",
    });
    g[GLOBAL_HOST_KEY] = spawned.host;
    return spawned.host;
  }

  if (!options) {
    try {
      // Optional in-process N-API addon (`crates/atomic-napi`).
      const modName = "@atomic/native";
      const nativeMod = await import(/* webpackIgnore: true */ modName) as {
        AtomicHost: new (config?: { dbPath?: string }) => NativeHostBinding;
      };
      const host = new NativeHostClient(new nativeMod.AtomicHost({ dbPath: process.env.ATOMIC_JOURNAL_DB }));
      g[GLOBAL_HOST_KEY] = host;
      return host;
    } catch {
      // Fall through to embedded local durable host.
    }
  }

  const local = new LocalDurableHost({
    dbPath: options?.dbPath ?? process.env.ATOMIC_JOURNAL_DB ?? ":memory:",
    endpoint: options?.endpoint,
  });
  if (!options) g[GLOBAL_HOST_KEY] = local;
  return local;
}
