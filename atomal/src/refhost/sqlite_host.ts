import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import {
  type CreateBeadRequest,
  type FoldPage,
  type FoldResult,
  HOST_PROTOCOL,
  HostError,
  type HostKind,
  type JournalEntry,
  type Json,
  type Key,
  MAX_FOLD_PAGE_ENTRIES,
  type ReadyBead,
  RENDERER_CHECKPOINT_FORMAT,
} from "../host.ts";
import { MAX_FRAME_BYTES } from "../channel/wire.ts";
import { checkKey, decodeKey, encodeKey as encodeCanonicalKey, KeyError } from "../keys.ts";
import type {
  HostContext,
  HostModule,
  JournalState,
  ModuleInstance,
  ReferenceHostMethods,
  ReferenceHostOptions,
} from "./context.ts";
import { commandsModule } from "./commands.ts";
import { effectsModule } from "./effects.ts";
import { signalsModule } from "./signals.ts";
import { timersModule } from "./timers.ts";

export type { ReferenceHostOptions } from "./context.ts";

export interface ReferenceHost extends ReferenceHostMethods {
  /** Runs every module's due host-side work once: timers, ask timeouts, signal delivery, dispatch. */
  tick(): Promise<void>;
  /** Resolves when background work started by this host (in-flight dispatches) has finished. */
  drain(): Promise<void>;
  closeDatabase(): void;
}

/** The modules a reference host is built from, in the order their schemas run. */
export const defaultModules: readonly HostModule[] = [
  effectsModule,
  timersModule,
  signalsModule,
  commandsModule,
];

const allMethods = [
  "hello",
  "append",
  "fold",
  "snapshot",
  "ready",
  "claim",
  "heartbeat",
  "close",
  "read",
  "propose",
  "hold",
  "ask",
  "setTimer",
  "readSignals",
  "command",
  "turn",
  "createBead",
  "answer",
  "post",
  "ledger",
] as const satisfies readonly (keyof ReferenceHostMethods)[];

interface JournalRow {
  id: string;
  epoch: number;
  holder: string | null;
  lease_until: number | null;
  status: "open" | "closed";
  bead: string;
}

interface EntryRow {
  journal: string;
  seq: number;
  key: string;
  kind: JournalEntry["kind"];
  payload: string;
  epoch: number;
  answers: number | null;
}

interface SnapshotRow {
  up_to: number;
  state: string;
}

const encoder = new TextEncoder();
const rendererKinds = new Set(["read", "state", "delivery", "settle", "error", "admission"]);
const uniqueKeyKinds = "kind IN ('read', 'settle', 'error', 'admission')";

function encodeKey(key: Key, journal: string): string {
  if (!Array.isArray(key) || key.length === 0) {
    throw new HostError("invalid", "An entry key must have at least one segment");
  }
  try {
    checkKey(key);
  } catch (error) {
    if (error instanceof KeyError) throw new HostError("invalid", "Invalid entry key segment");
    throw error;
  }
  if (key[0].name !== journal) {
    throw new HostError("invalid", "An entry key must start with its journal id");
  }
  return encodeCanonicalKey(key);
}

function decodeEntry(row: EntryRow): JournalEntry {
  return {
    journal: row.journal,
    seq: row.seq,
    key: decodeKey(row.key),
    kind: row.kind,
    payload: JSON.parse(row.payload) as Json,
    epoch: row.epoch,
    ...(row.answers === null ? {} : { answers: row.answers }),
  };
}

/** The write lock could not be acquired. The operation and COMMIT did not run. */
export class WriteBusyError extends HostError {
  constructor(error: Error) {
    super("unavailable", `SQLite transaction failed: ${error}`);
  }
}

const sqliteBusy = 5;
const writeWait = new Int32Array(new SharedArrayBuffer(Int32Array.BYTES_PER_ELEMENT));
const writerYieldMs = 1;

function isSqliteBusy(error: unknown): error is Error {
  if (!(error instanceof Error) || !("code" in error) || error.code !== "ERR_SQLITE_ERROR") return false;
  if ("errcode" in error && typeof error.errcode === "number") {
    // The low byte is the primary SQLite result code, also for extended BUSY codes.
    return (error.errcode & 0xff) === sqliteBusy;
  }
  // Deno's SQLite binding reports the SQLite message without a numeric result code.
  return error.message === "database is locked";
}

function beginImmediate(db: DatabaseSync, busyTimeoutMs: number): void {
  const deadline = performance.now() + busyTimeoutMs;
  while (true) {
    try {
      db.exec("BEGIN IMMEDIATE");
      return;
    } catch (error) {
      if (!isSqliteBusy(error)) throw error;
      const remaining = deadline - performance.now();
      if (remaining <= 0) throw new WriteBusyError(error);
      // SQLite's growing poll interval can repeatedly miss the brief gap between writers.
      // Keep polling intervals short and jittered so different processes spread out their attempts.
      Atomics.wait(writeWait, 0, 0, Math.min(0.1 + Math.random() * 0.7, remaining));
      if (performance.now() >= deadline) throw new WriteBusyError(error);
    }
  }
}

function transact<T>(
  db: DatabaseSync,
  begin: "BEGIN" | "BEGIN IMMEDIATE",
  operation: () => T,
  { busyTimeoutMs = 0, promoteToFull = false, yieldAfterFullCommit = false } = {},
): T {
  try {
    if (promoteToFull) db.exec("PRAGMA synchronous = FULL");
    try {
      let began = false;
      try {
        if (begin === "BEGIN IMMEDIATE") {
          // Limit the custom polling to lock acquisition and keep SQLite's timeout for other SQL.
          if (busyTimeoutMs > 0) db.exec("PRAGMA busy_timeout = 0");
          try {
            beginImmediate(db, busyTimeoutMs);
            began = true;
          } finally {
            if (busyTimeoutMs > 0) db.exec(`PRAGMA busy_timeout = ${busyTimeoutMs}`);
          }
        } else {
          db.exec(begin);
          began = true;
        }
        const result = operation();
        const commitStarted = yieldAfterFullCommit ? performance.now() : undefined;
        db.exec("COMMIT");
        if (commitStarted !== undefined && performance.now() - commitStarted >= 2 * writerYieldMs) {
          // Leave a gap after a slow sync so a polling writer can acquire the released lock.
          Atomics.wait(writeWait, 0, 0, writerYieldMs);
        }
        return result;
      } catch (error) {
        if (began && db.isTransaction) db.exec("ROLLBACK");
        throw error;
      }
    } finally {
      if (promoteToFull && !db.isTransaction) db.exec("PRAGMA synchronous = NORMAL");
    }
  } catch (error) {
    if (error instanceof HostError) throw error;
    throw new HostError("unavailable", `SQLite transaction failed: ${error}`);
  }
}

function unavailable(method: string): () => Promise<never> {
  return async () => {
    throw new HostError("unavailable", `${method} is unavailable on the reference host`);
  };
}

export function openReferenceHost(
  opts: ReferenceHostOptions,
  modules: readonly HostModule[] = defaultModules,
): ReferenceHost {
  const now = opts.now ?? Date.now;
  const { synchronous = "normal" } = opts;
  if (synchronous !== "normal" && synchronous !== "full") {
    throw new HostError("invalid", "SQLite synchronous must be normal or full");
  }
  const busyTimeoutMs = opts.busyTimeoutMs ?? 5_000;
  if (!Number.isInteger(busyTimeoutMs) || busyTimeoutMs < 0 || busyTimeoutMs > 2_147_483_647) {
    throw new HostError("invalid", "The SQLite busy timeout must be a nonnegative 32-bit integer");
  }
  const db = new DatabaseSync(opts.path);
  try {
    db.exec(`PRAGMA busy_timeout = ${busyTimeoutMs}`);
    if (db.prepare("PRAGMA journal_mode = WAL").get()?.journal_mode !== "wal") {
      throw new HostError("unavailable", "SQLite WAL mode is unavailable");
    }
    db.exec(synchronous === "normal" ? "PRAGMA synchronous = NORMAL" : "PRAGMA synchronous = FULL");
    const write: HostContext["write"] = (op, { durable = false } = {}) =>
      transact(db, "BEGIN IMMEDIATE", op, {
        busyTimeoutMs,
        promoteToFull: durable && synchronous === "normal",
        yieldAfterFullCommit: synchronous === "full" && busyTimeoutMs > 0,
      });
    write(() => {
      db.exec(`
        CREATE TABLE IF NOT EXISTS journals (
          id TEXT PRIMARY KEY,
          epoch INTEGER NOT NULL DEFAULT 0,
          holder TEXT,
          lease_until REAL,
          status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
          bead TEXT NOT NULL,
          close_result TEXT
        );
        CREATE TABLE IF NOT EXISTS entries (
          seq INTEGER PRIMARY KEY AUTOINCREMENT,
          journal TEXT NOT NULL REFERENCES journals(id),
          key TEXT NOT NULL,
          kind TEXT NOT NULL,
          payload TEXT NOT NULL,
          epoch INTEGER NOT NULL,
          answers INTEGER REFERENCES entries(seq)
        );
        CREATE INDEX IF NOT EXISTS entries_by_journal ON entries(journal, seq);
        CREATE UNIQUE INDEX IF NOT EXISTS entries_unique_key
          ON entries(journal, kind, key) WHERE ${uniqueKeyKinds};
        CREATE UNIQUE INDEX IF NOT EXISTS entries_unique_delivery
          ON entries(journal, answers) WHERE kind = 'delivery';
        CREATE TABLE IF NOT EXISTS snapshots (
          journal TEXT PRIMARY KEY REFERENCES journals(id),
          up_to INTEGER NOT NULL,
          state TEXT NOT NULL
        );
      `);
      for (const module of modules) if (module.schema) db.exec(module.schema);
    });

    const insertJournal = db.prepare("INSERT INTO journals (id, bead) VALUES (?, ?)");
    const getJournal = db.prepare(
      "SELECT id, epoch, holder, lease_until, status, bead FROM journals WHERE id = ?",
    );
    const claimJournal = db.prepare(
      "UPDATE journals SET epoch = ?, holder = ?, lease_until = ? WHERE id = ?",
    );
    const listOpen = db.prepare(
      "SELECT id, holder, lease_until, bead FROM journals WHERE status = 'open' ORDER BY id",
    );
    const renewLease = db.prepare("UPDATE journals SET lease_until = ? WHERE id = ?");
    const closeJournal = db.prepare("UPDATE journals SET status = 'closed', close_result = ? WHERE id = ?");
    const getHead = db.prepare("SELECT COALESCE(MAX(seq), 0) AS head FROM entries WHERE journal = ?");
    const getEntries = db.prepare("SELECT * FROM entries WHERE journal = ? AND seq > ? ORDER BY seq");
    const getEntryPrefix = db.prepare("SELECT * FROM entries WHERE journal = ? AND seq <= ? ORDER BY seq");
    const getAnswer = db.prepare("SELECT seq FROM entries WHERE journal = ? AND seq = ?");
    const getDelivery = db.prepare(
      "SELECT * FROM entries WHERE journal = ? AND answers = ? AND kind = 'delivery'",
    );
    const getKeyedEntry = db.prepare(
      `SELECT * FROM entries WHERE journal = ? AND kind = ? AND key = ? AND ${uniqueKeyKinds}`,
    );
    const insertEntry = db.prepare(`
      INSERT INTO entries (journal, key, kind, payload, epoch, answers)
      VALUES (?, ?, ?, ?, ?, ?) RETURNING *
    `);
    const getSnapshot = db.prepare("SELECT up_to, state FROM snapshots WHERE journal = ?");
    const getSnapshotBoundary = db.prepare("SELECT up_to FROM snapshots WHERE journal = ?");
    const getEntryPage = db.prepare(
      "SELECT * FROM entries WHERE journal = ? AND seq > ? AND seq <= ? ORDER BY seq LIMIT ?",
    );
    const putSnapshot = db.prepare(`
      INSERT INTO snapshots (journal, up_to, state) VALUES (?, ?, ?)
      ON CONFLICT(journal) DO UPDATE SET up_to = excluded.up_to, state = excluded.state
    `);

    function loadJournal(journal: string): JournalRow {
      const row = getJournal.get(journal) as JournalRow | undefined;
      if (!row) throw new HostError("not-found", `Unknown journal: ${journal}`);
      return row;
    }

    function checkEpoch(journal: string, epoch: number, row: { epoch: number }): void {
      if (row.epoch !== epoch) {
        throw new HostError("stale-epoch", `Epoch ${epoch} is stale for journal ${journal}`);
      }
    }

    function head(journal: string): number {
      return (getHead.get(journal) as { head: number }).head;
    }

    // Rebuild typed snapshots from committed rows on write and recovery. Recovery rereads the
    // prefix to cover old unchecked snapshots. Incremental folds bypass snapshot resolution.
    function snapshotState(journal: string, upTo: number, state: Json): Json {
      if (
        state === null || typeof state !== "object" || Array.isArray(state) ||
        state.format !== RENDERER_CHECKPOINT_FORMAT
      ) {
        return state;
      }
      const rows = getEntryPrefix.all(journal, upTo) as unknown as EntryRow[];
      return { format: RENDERER_CHECKPOINT_FORMAT, entries: rows.map(decodeEntry) } as unknown as Json;
    }

    const boundedFold = (
      journal: string,
      epoch: number,
      head: number,
      after: number,
      through: number,
      includeCheckpoint: boolean,
    ): FoldResult => {
      if (through < after || through > head) {
        throw new HostError("invalid", "Fold page is outside the journal range");
      }
      const checkpoint = includeCheckpoint
        ? getSnapshotBoundary.get(journal) as Pick<SnapshotRow, "up_to"> | undefined
        : undefined;
      const page: FoldPage = {
        through,
        nextAfter: Number.MAX_SAFE_INTEGER,
        ...(checkpoint ? { snapshotUpTo: checkpoint.up_to } : {}),
      };
      const result: FoldResult = { journal, epoch, head, page, entries: [] };
      // Reserve the largest legal call ID and cursor, plus the newline. Each encoded
      // entry and its optional comma are measured once.
      let bytes = encoder.encode(JSON.stringify({ id: Number.MAX_SAFE_INTEGER, result }) + "\n").byteLength;
      for (
        const row of getEntryPage.iterate(journal, after, through, MAX_FOLD_PAGE_ENTRIES + 1) as Iterable<
          EntryRow
        >
      ) {
        if (result.entries.length === MAX_FOLD_PAGE_ENTRIES) {
          page.nextAfter = result.entries.at(-1)!.seq;
          return result;
        }
        const entry = decodeEntry(row);
        bytes += encoder.encode(JSON.stringify(entry)).byteLength + Number(result.entries.length > 0);
        if (bytes > MAX_FRAME_BYTES) {
          const previous = result.entries.at(-1);
          if (!previous) throw new HostError("invalid", "Journal entry exceeds the fold frame limit");
          page.nextAfter = previous.seq;
          return result;
        }
        result.entries.push(entry);
      }
      page.nextAfter = through;
      return result;
    };

    function leaseDeadline(at: number, ttlMs: number): number {
      const until = at + ttlMs;
      if (!Number.isFinite(until)) throw new HostError("invalid", "The lease deadline must be finite");
      return until;
    }

    const ctx: HostContext = {
      db,
      options: opts,
      instance: crypto.randomUUID(),
      now,
      write,
      read: (op) => transact(db, "BEGIN", op),
      journal(id): JournalState {
        const row = loadJournal(id);
        return {
          id: row.id,
          epoch: row.epoch,
          holder: row.holder,
          leaseUntil: row.lease_until,
          status: row.status,
          bead: JSON.parse(row.bead) as CreateBeadRequest,
        };
      },
      checkEpoch(journal, epoch) {
        checkEpoch(journal.id, epoch, journal);
        if (journal.status === "closed") {
          throw new HostError("stale-epoch", `Journal is closed: ${journal.id}`);
        }
      },
      encodeKey,
      decodeKey,
      appendHostEntry(journal, entry: { key: Key; kind: HostKind; payload: Json }) {
        if (!db.isTransaction) throw new Error("appendHostEntry must run inside a write transaction");
        const { epoch } = loadJournal(journal);
        const inserted = insertEntry.get(
          journal,
          encodeKey(entry.key, journal),
          entry.kind,
          JSON.stringify(entry.payload),
          epoch,
          null,
        ) as unknown as EntryRow;
        return decodeEntry(inserted);
      },
      failpoint(name) {
        opts.failpoint?.(name);
      },
    };

    const instances: ModuleInstance[] = modules.map((module) => module.open(ctx));

    async function tick(): Promise<void> {
      for (const instance of instances) await instance.tick?.();
    }

    const core: Partial<ReferenceHostMethods> = {
      async hello({ protocol }) {
        if (protocol !== HOST_PROTOCOL) {
          throw new HostError("protocol", `Expected host protocol ${HOST_PROTOCOL}, received ${protocol}`);
        }
        return { protocol: HOST_PROTOCOL, host: "reference-sqlite" };
      },

      async createBead(req) {
        ctx.write(() => {
          if (getJournal.get(req.journal)) {
            throw new HostError("invalid", `Journal already exists: ${req.journal}`);
          }
          insertJournal.run(req.journal, JSON.stringify(req));
        }, { durable: true });
      },

      async ready({ worker, filter, waitMs }) {
        const deadline = performance.now() + (waitMs ?? 0);
        while (true) {
          const at = now();
          const rows = listOpen.all() as unknown as {
            id: string;
            holder: string | null;
            lease_until: number | null;
            bead: string;
          }[];
          const beads: ReadyBead[] = [];
          for (const row of rows) {
            if (filter?.prefix !== undefined && !row.id.startsWith(filter.prefix)) continue;
            const { type } = JSON.parse(row.bead) as CreateBeadRequest;
            if (filter?.types !== undefined && (type === undefined || !filter.types.includes(type))) continue;
            const live = row.holder !== null && row.lease_until !== null && row.lease_until > at;
            if (live && row.holder !== worker) continue;
            beads.push({
              journal: row.id,
              ...(type === undefined ? {} : { type }),
              held: live,
              ...(live ? { leaseUntil: row.lease_until! } : {}),
            });
          }
          const remaining = deadline - performance.now();
          if (beads.length > 0 || remaining <= 0) return { beads };
          await delay(Math.min(25, remaining));
        }
      },

      async claim({ journal, worker, ttlMs }) {
        return write(() => {
          const row = loadJournal(journal);
          if (row.status === "closed") return { status: "closed" };
          const at = now();
          if (row.holder !== null && row.lease_until !== null && row.lease_until > at) {
            return { status: "busy", holder: row.holder, leaseUntil: row.lease_until };
          }
          const epoch = row.epoch + 1;
          const leaseUntil = leaseDeadline(at, ttlMs);
          claimJournal.run(epoch, worker, leaseUntil, journal);
          return { status: "held", epoch, leaseUntil };
        });
      },

      async heartbeat({ journal, epoch, ttlMs }) {
        return write(() => {
          const row = loadJournal(journal);
          checkEpoch(journal, epoch, row);
          if (row.status === "closed") {
            throw new HostError("stale-epoch", `Journal is closed: ${journal}`);
          }
          const leaseUntil = leaseDeadline(now(), ttlMs);
          renewLease.run(leaseUntil, journal);
          return { leaseUntil };
        });
      },

      async append({ journal, epoch, entries }) {
        return write(() => {
          const row = loadJournal(journal);
          checkEpoch(journal, epoch, row);
          if (row.status === "closed") {
            throw new HostError("stale-epoch", `Journal is closed: ${journal}`);
          }
          if (!Array.isArray(entries) || entries.length === 0) {
            throw new HostError("invalid", "An append batch must have at least one entry");
          }

          return {
            entries: entries.map((entry) => {
              const { kind, answers } = entry;
              if (!rendererKinds.has(kind)) {
                throw new HostError("invalid", `The renderer cannot append kind: ${kind}`);
              }
              const key = encodeKey(entry.key, journal);
              let existing: EntryRow | undefined;
              if (kind === "delivery") {
                if (answers === undefined) {
                  throw new HostError("invalid", "A delivery must specify answers");
                }
                if (!Number.isSafeInteger(answers) || !getAnswer.get(journal, answers)) {
                  throw new HostError(
                    "invalid",
                    `Delivery answer ${answers} is missing from journal ${journal}`,
                  );
                }
                existing = getDelivery.get(journal, answers) as EntryRow | undefined;
              } else {
                if ("answers" in entry) {
                  throw new HostError("invalid", "Only a delivery may specify answers");
                }
                if (kind !== "state") {
                  existing = getKeyedEntry.get(journal, kind, key) as EntryRow | undefined;
                }
              }
              if (existing) return { entry: decodeEntry(existing), existing: true };

              const inserted = insertEntry.get(
                journal,
                key,
                kind,
                JSON.stringify(entry.payload),
                epoch,
                answers ?? null,
              ) as unknown as EntryRow;
              return { entry: decodeEntry(inserted), existing: false };
            }),
          };
        });
      },

      async fold({ journal, after, waitMs, page }) {
        if (
          page !== undefined && (
            !page || typeof page !== "object" || Array.isArray(page) ||
            (after !== undefined && (!Number.isSafeInteger(after) || after < 0)) ||
            (page.through !== undefined &&
              (!Number.isSafeInteger(page.through) || page.through < (after ?? 0) || waitMs !== undefined))
          )
        ) throw new HostError("invalid", "Invalid fold page cursor");
        const deadline = performance.now() + (waitMs ?? 0);
        while (true) {
          await tick();
          const result = transact(db, "BEGIN", () => {
            const { epoch } = loadJournal(journal);
            const latest = head(journal);
            if (page) {
              return boundedFold(
                journal,
                epoch,
                latest,
                after ?? 0,
                page.through ?? latest,
                (after === undefined || after === 0) && page.through === undefined && waitMs === undefined,
              );
            }
            const snapshot = after === undefined
              ? getSnapshot.get(journal) as SnapshotRow | undefined
              : undefined;
            const entries = getEntries.all(journal, after ?? snapshot?.up_to ?? 0) as unknown as EntryRow[];
            return {
              journal,
              epoch,
              head: latest,
              ...(snapshot
                ? {
                  snapshot: {
                    upTo: snapshot.up_to,
                    state: snapshotState(journal, snapshot.up_to, JSON.parse(snapshot.state) as Json),
                  },
                }
                : {}),
              entries: entries.map(decodeEntry),
            };
          });
          const remaining = deadline - performance.now();
          if (after === undefined || result.entries.length > 0 || remaining <= 0) return result;
          await delay(Math.min(25, remaining));
        }
      },

      async snapshot({ journal, epoch, upTo, state }) {
        write(() => {
          const row = loadJournal(journal);
          checkEpoch(journal, epoch, row);
          if (row.status === "closed") {
            throw new HostError("stale-epoch", `Journal is closed: ${journal}`);
          }
          if (!Number.isSafeInteger(upTo) || upTo < 0 || upTo > head(journal)) {
            throw new HostError("invalid", `Snapshot sequence ${upTo} is outside the journal range`);
          }
          const isMarker = state !== null && typeof state === "object" && !Array.isArray(state) &&
            state.format === RENDERER_CHECKPOINT_FORMAT && !Object.hasOwn(state, "entries");
          putSnapshot.run(
            journal,
            upTo,
            JSON.stringify(isMarker ? state : snapshotState(journal, upTo, state)),
          );
        });
      },

      async close({ journal, epoch, status, result }) {
        ctx.write(() => {
          const row = loadJournal(journal);
          checkEpoch(journal, epoch, row);
          if (row.status === "closed") {
            throw new HostError("stale-epoch", `Journal is closed: ${journal}`);
          }
          closeJournal.run(JSON.stringify({ status, result }), journal);
        }, { durable: true });
      },
    };

    const served = new Map<string, string>(Object.keys(core).map((method) => [method, "core"]));
    const methods: Record<string, unknown> = { ...core };
    for (const [index, instance] of instances.entries()) {
      for (const [method, fn] of Object.entries(instance.methods)) {
        const owner = served.get(method);
        if (owner) throw new Error(`${method} is served by both ${owner} and ${modules[index].name}`);
        served.set(method, modules[index].name);
        methods[method] = fn;
      }
    }
    for (const method of allMethods) methods[method] ??= unavailable(method);

    return {
      ...(methods as unknown as ReferenceHostMethods),
      tick,
      async drain() {
        await Promise.all(instances.map((instance) => instance.drain?.()));
      },
      closeDatabase() {
        db.close();
      },
    };
  } catch (error) {
    db.close();
    throw error;
  }
}
