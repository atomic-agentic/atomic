import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import {
  type CommandRequest,
  type CommandResult,
  type Host,
  HOST_PROTOCOL,
  HostError,
  type JournalEntry,
  type Json,
  type Key,
  type Operator,
  type OperatorCommandRequest,
} from "../host.ts";

export interface ReferenceHostOptions {
  path: string;
  now?: () => number;
  busyTimeoutMs?: number;
}

export interface ReferenceHost extends Host, Operator {
  command(req: CommandRequest | OperatorCommandRequest): Promise<CommandResult>;
  closeDatabase(): void;
}

interface JournalRow {
  epoch: number;
  holder: string | null;
  lease_until: number | null;
  status: "open" | "closed";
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

const rendererKinds = new Set(["read", "state", "delivery", "settle", "error", "admission"]);
const uniqueKeyKinds = "kind IN ('read', 'settle', 'error', 'admission')";

function encodeKey(key: Key, journal: string): string {
  if (!Array.isArray(key) || key.length === 0) {
    throw new HostError("invalid", "An entry key must have at least one segment");
  }
  for (const segment of key) {
    if (
      typeof segment?.name !== "string" ||
      ("id" in segment && typeof segment.id !== "string") ||
      ("attempt" in segment && !Number.isFinite(segment.attempt))
    ) {
      throw new HostError("invalid", "Invalid entry key segment");
    }
  }
  if (key[0].name !== journal) {
    throw new HostError("invalid", "An entry key must start with its journal id");
  }
  return JSON.stringify(key.map((s) => [s.name, s.id ?? null, s.attempt ?? null]));
}

function decodeEntry(row: EntryRow): JournalEntry {
  const segments = JSON.parse(row.key) as [string, string | null, number | null][];
  return {
    journal: row.journal,
    seq: row.seq,
    key: segments.map(([name, id, attempt]) => ({
      name,
      ...(id === null ? {} : { id }),
      ...(attempt === null ? {} : { attempt }),
    })),
    kind: row.kind,
    payload: JSON.parse(row.payload) as Json,
    epoch: row.epoch,
    ...(row.answers === null ? {} : { answers: row.answers }),
  };
}

function transact<T>(db: DatabaseSync, begin: "BEGIN" | "BEGIN IMMEDIATE", operation: () => T): T {
  try {
    db.exec(begin);
    try {
      const result = operation();
      db.exec("COMMIT");
      return result;
    } catch (error) {
      if (db.isTransaction) db.exec("ROLLBACK");
      throw error;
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

export function openReferenceHost(opts: ReferenceHostOptions): ReferenceHost {
  const now = opts.now ?? Date.now;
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
    transact(db, "BEGIN IMMEDIATE", () => {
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
    });

    const insertJournal = db.prepare("INSERT INTO journals (id, bead) VALUES (?, ?)");
    const getJournal = db.prepare("SELECT epoch, holder, lease_until, status FROM journals WHERE id = ?");
    const claimJournal = db.prepare(
      "UPDATE journals SET epoch = ?, holder = ?, lease_until = ? WHERE id = ?",
    );
    const renewLease = db.prepare("UPDATE journals SET lease_until = ? WHERE id = ?");
    const closeJournal = db.prepare("UPDATE journals SET status = 'closed', close_result = ? WHERE id = ?");
    const getHead = db.prepare("SELECT COALESCE(MAX(seq), 0) AS head FROM entries WHERE journal = ?");
    const getEntries = db.prepare("SELECT * FROM entries WHERE journal = ? AND seq > ? ORDER BY seq");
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
    const putSnapshot = db.prepare(`
      INSERT INTO snapshots (journal, up_to, state) VALUES (?, ?, ?)
      ON CONFLICT(journal) DO UPDATE SET up_to = excluded.up_to, state = excluded.state
    `);

    function loadJournal(journal: string): JournalRow {
      const row = getJournal.get(journal) as JournalRow | undefined;
      if (!row) throw new HostError("not-found", `Unknown journal: ${journal}`);
      return row;
    }

    function checkEpoch(journal: string, epoch: number, row: JournalRow): void {
      if (row.epoch !== epoch) {
        throw new HostError("stale-epoch", `Epoch ${epoch} is stale for journal ${journal}`);
      }
    }

    function head(journal: string): number {
      return (getHead.get(journal) as { head: number }).head;
    }

    function leaseDeadline(at: number, ttlMs: number): number {
      const until = at + ttlMs;
      if (!Number.isFinite(until)) throw new HostError("invalid", "The lease deadline must be finite");
      return until;
    }

    return {
      async hello({ protocol }) {
        if (protocol !== HOST_PROTOCOL) {
          throw new HostError("protocol", `Expected host protocol ${HOST_PROTOCOL}, received ${protocol}`);
        }
        return { protocol: HOST_PROTOCOL, host: "reference-sqlite" };
      },

      async createBead(req) {
        transact(db, "BEGIN IMMEDIATE", () => {
          if (getJournal.get(req.journal)) {
            throw new HostError("invalid", `Journal already exists: ${req.journal}`);
          }
          insertJournal.run(req.journal, JSON.stringify(req));
        });
      },

      async claim({ journal, worker, ttlMs }) {
        return transact(db, "BEGIN IMMEDIATE", () => {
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
        return transact(db, "BEGIN IMMEDIATE", () => {
          checkEpoch(journal, epoch, loadJournal(journal));
          const leaseUntil = leaseDeadline(now(), ttlMs);
          renewLease.run(leaseUntil, journal);
          return { leaseUntil };
        });
      },

      async append({ journal, epoch, entries }) {
        return transact(db, "BEGIN IMMEDIATE", () => {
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

      async fold({ journal, after, waitMs }) {
        const deadline = performance.now() + (waitMs ?? 0);
        while (true) {
          const result = transact(db, "BEGIN", () => {
            const { epoch } = loadJournal(journal);
            const snapshot = after === undefined
              ? getSnapshot.get(journal) as SnapshotRow | undefined
              : undefined;
            const entries = getEntries.all(journal, after ?? snapshot?.up_to ?? 0) as unknown as EntryRow[];
            return {
              journal,
              epoch,
              head: head(journal),
              ...(snapshot
                ? { snapshot: { upTo: snapshot.up_to, state: JSON.parse(snapshot.state) as Json } }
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
        transact(db, "BEGIN IMMEDIATE", () => {
          checkEpoch(journal, epoch, loadJournal(journal));
          if (!Number.isSafeInteger(upTo) || upTo < 0 || upTo > head(journal)) {
            throw new HostError("invalid", `Snapshot sequence ${upTo} is outside the journal range`);
          }
          putSnapshot.run(journal, upTo, JSON.stringify(state));
        });
      },

      async close({ journal, epoch, status, result }) {
        transact(db, "BEGIN IMMEDIATE", () => {
          checkEpoch(journal, epoch, loadJournal(journal));
          closeJournal.run(JSON.stringify({ status, result }), journal);
        });
      },

      read: unavailable("read"),
      propose: unavailable("propose"),
      hold: unavailable("hold"),
      ask: unavailable("ask"),
      setTimer: unavailable("setTimer"),
      readSignals: unavailable("readSignals"),
      command: unavailable("command"),
      turn: unavailable("turn"),
      answer: unavailable("answer"),
      post: unavailable("post"),
      ledger: unavailable("ledger"),

      closeDatabase() {
        db.close();
      },
    };
  } catch (error) {
    db.close();
    throw error;
  }
}
