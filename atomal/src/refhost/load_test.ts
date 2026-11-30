import { assert, assertEquals, assertThrows } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import type { AppendEntry, JournalEntry, Key } from "../host.ts";
import { HostError } from "../host.ts";
import type { HostContext, HostModule } from "./context.ts";
import { openReferenceHost } from "./sqlite_host.ts";
import {
  fileExists,
  loadReady,
  type LoadResult,
  loadResult,
  loadStart,
  waitForExit,
  withWorkers,
} from "./testing/kill_worker.ts";

const appendsPerWorker = 500;
const fullAppendsPerWorker = 200;
const bareCommits = 120;
const minFourWorkerRate = 200;
const minFullRateFraction = 0.5;
const maxFullAppendMs = 2_000;
const maxFullFoldMs = 2_000;
const maxSnapshotEntries = 300;
const checkFullPerformance = Deno.permissions.querySync({ name: "env", variable: "ATOMAL_LOAD" }).state ===
    "granted" && Deno.env.get("ATOMAL_LOAD") === "1";

function verifyEntries(
  entries: JournalEntry[],
  journal: string,
  epoch: number,
  workers: string[],
  count: number,
) {
  assertEquals(entries.length, workers.length * count, journal);
  const nextByWorker = new Map(workers.map((worker) => [worker, 0]));
  let previous = 0;
  for (const entry of entries) {
    assert(entry.seq > previous, `${journal} seq ${entry.seq} follows ${previous}`);
    previous = entry.seq;
    const worker = entry.key[1]?.name;
    const index = nextByWorker.get(worker);
    assert(
      index !== undefined && index < count,
      `Unexpected append from ${worker} at ${entry.seq}`,
    );
    assertEquals(entry, {
      journal,
      epoch,
      seq: entry.seq,
      key: [{ name: journal }, { name: worker, id: String(index) }],
      kind: "state",
      payload: { value: index },
    });
    nextByWorker.set(worker, index + 1);
  }
  assertEquals([...nextByWorker.values()], workers.map(() => count));
}

function percentile(sorted: number[], fraction: number): string {
  return sorted[Math.ceil(sorted.length * fraction) - 1].toFixed(3);
}

function measureBareFullRate(path: string): number {
  const db = new DatabaseSync(path);
  try {
    assertEquals(db.prepare("PRAGMA journal_mode = WAL").get()?.journal_mode, "wal");
    db.exec("PRAGMA synchronous = FULL; CREATE TABLE writes (value INTEGER NOT NULL)");
    assertEquals(db.prepare("PRAGMA synchronous").get()?.synchronous, 2);
    const insert = db.prepare("INSERT INTO writes VALUES (?)");
    const started = performance.now();
    for (let index = 0; index < bareCommits; index++) {
      db.exec("BEGIN IMMEDIATE");
      insert.run(index);
      db.exec("COMMIT");
    }
    const rate = (bareCommits * 1_000) / (performance.now() - started);
    console.log(`disk sync mode=full count=${bareCommits} rate=${rate.toFixed(0)}/s`);
    return rate;
  } finally {
    db.close();
  }
}

function reportFullTail(appends: LoadResult["appends"]) {
  const timings = appends.map(({ elapsedMs, timing }) => {
    assert(timing, "Missing FULL append timing");
    const { lockWaitMs, transactionMs, commitMs } = timing;
    assert(Number.isFinite(lockWaitMs) && lockWaitMs >= 0, `Invalid lock wait: ${lockWaitMs}`);
    assert(Number.isFinite(commitMs) && commitMs >= 0, `Invalid COMMIT duration: ${commitMs}`);
    assert(
      Number.isFinite(transactionMs) && transactionMs >= commitMs && lockWaitMs + transactionMs <= elapsedMs,
      `Invalid transaction duration: ${transactionMs} for append of ${elapsedMs} ms`,
    );
    return { elapsedMs, lockWaitMs, transactionMs, commitMs };
  });
  const slowest = timings.slice(-Math.ceil(timings.length * 0.01)).reverse();
  const maxCommitMs = Math.max(...timings.map(({ commitMs }) => commitMs));
  console.log(`FULL tail slowest=${slowest.length}/${timings.length} maxCOMMIT=${maxCommitMs.toFixed(3)}ms`);
  for (const { elapsedMs, lockWaitMs, transactionMs, commitMs } of slowest) {
    console.log(
      `  append=${elapsedMs.toFixed(3)}ms lockWait=${lockWaitMs.toFixed(3)}ms ` +
        `throughCOMMIT=${transactionMs.toFixed(3)}ms COMMIT=${commitMs.toFixed(3)}ms`,
    );
  }
}

function measureAppends(processes: number, shared: boolean, synchronous?: "full") {
  return withWorkers("append-load-", 120_000, async ({ dir, path, signal, spawn }) => {
    const workers = Array.from({ length: processes }, (_, index) => `writer-${index + 1}`);
    const journals = shared ? ["shared"] : workers;
    const count = synchronous === "full" ? fullAppendsPerWorker : appendsPerWorker;
    const measureFull = synchronous === "full" && checkFullPerformance;
    const host = openReferenceHost({ path, synchronous });
    try {
      for (const journal of journals) await host.createBead({ journal, effects: {} });
      let sharedEpoch: number | undefined;
      if (shared) {
        const claim = await host.claim({ journal: journals[0], worker: "shared-holder", ttlMs: 60_000 });
        assert(claim.status === "held", `Shared claim ${claim.status}`);
        sharedEpoch = claim.epoch;
      }
      const children = workers.map((worker) =>
        spawn(worker, [
          "--load",
          path,
          worker,
          shared ? journals[0] : worker,
          String(count),
          measureFull ? "full-timed" : synchronous ?? "default",
          ...(sharedEpoch === undefined ? [] : [String(sharedEpoch)]),
        ])
      );
      while (
        !(await Promise.all(workers.map((worker) => fileExists(loadReady(dir, worker))))).every(Boolean)
      ) {
        for (const { name, status } of children) {
          assert(!status, `${name} exited before the start barrier: ${JSON.stringify(status)}`);
        }
        await delay(2, undefined, { signal });
      }

      const bareRate = measureFull ? measureBareFullRate(`${dir}/bare.db`) : undefined;
      // All connections and claims are ready. Timing starts at the release of the writers.
      const started = performance.now();
      await Deno.writeTextFile(loadStart(dir), "");
      const statuses = await waitForExit(children, signal);
      const elapsed = performance.now() - started;
      for (const [index, status] of statuses.entries()) {
        assert(status.success, `${workers[index]} load failed: ${JSON.stringify(status)}`);
      }

      const results = await Promise.all(workers.map(async (worker) => {
        const result = JSON.parse(await Deno.readTextFile(loadResult(dir, worker))) as LoadResult;
        assertEquals(result.appends.length, count, worker);
        assert(
          result.appends.every(({ elapsedMs }) => Number.isFinite(elapsedMs) && elapsedMs >= 0),
          worker,
        );
        assert(Number.isSafeInteger(result.retries) && result.retries >= 0, worker);
        return result;
      }));
      const appends = results.flatMap(({ appends }) => appends).sort((a, b) => a.elapsedMs - b.elapsedMs);
      const latencies = appends.map(({ elapsedMs }) => elapsedMs);
      const retries = results.reduce((sum, result) => sum + result.retries, 0);
      const rate = (latencies.length * 1_000) / elapsed;
      const maxLatency = latencies[latencies.length - 1];
      console.log(
        `appends mode=${synchronous ?? "default"} processes=${processes} ` +
          `journals=${journals.length} count=${latencies.length} ` +
          `rate=${rate.toFixed(0)}/s p50=${percentile(latencies, 0.50)}ms p99=${
            percentile(latencies, 0.99)
          }ms ` +
          `max=${maxLatency.toFixed(3)}ms unavailableRetries=${retries}`,
      );
      for (const journal of journals) {
        const fold = await host.fold({ journal, after: 0 });
        assertEquals(fold.epoch, sharedEpoch ?? 1, journal);
        verifyEntries(fold.entries, journal, fold.epoch, shared ? workers : [journal], count);
      }
      if (bareRate !== undefined) {
        reportFullTail(appends);
        const minimum = bareRate * minFullRateFraction;
        assert(rate >= minimum, `FULL append rate ${rate}/s is below ${minimum}/s`);
        assert(maxLatency <= maxFullAppendMs, `Slowest FULL append took ${maxLatency} ms`);
      } else if (synchronous !== "full" && !shared && processes === 4) {
        assert(rate >= minFourWorkerRate, `Four-worker append rate ${rate}/s`);
      }
    } finally {
      host.closeDatabase();
    }
  });
}

for (const processes of [1, 2, 4, 8]) {
  const limit = processes === 4 ? ` (≥ ${minFourWorkerRate}/s)` : "";
  Deno.test({
    name: `append load with ${processes} writer processes${limit}`,
    fn: () => measureAppends(processes, false),
  });
}

Deno.test({
  name: "four writers sharing one journal and epoch record 2,000 unique, ordered appends",
  fn: () => measureAppends(4, true),
});

const fullLoadName = `four FULL writers record ${
  4 * fullAppendsPerWorker
} unique, ordered appends under their epochs`;
Deno.test({
  name: checkFullPerformance
    ? `${fullLoadName} (≥ ${minFullRateFraction * 100}% of bare FULL rate over ${bareCommits} commits, ` +
      `max ≤ ${maxFullAppendMs} ms)`
    : fullLoadName,
  fn: () => measureAppends(4, false, "full"),
});

Deno.test("durable writes use FULL and restore NORMAL after commit and rollback", () =>
  withWorkers("durable-append-", 15_000, async ({ path }) => {
    let context: HostContext | undefined;
    const observer: HostModule = {
      name: "observe-sync",
      open(ctx) {
        context = ctx;
        return { methods: {} };
      },
    };
    const host = openReferenceHost({ path }, [observer]);
    try {
      assert(context);
      const { db, write } = context;
      const mode = () => db.prepare("PRAGMA synchronous").get()?.synchronous;
      assertEquals(mode(), 1);

      const modes: unknown[] = [];
      db.function("record_sync_mode", () => {
        modes.push(mode());
        return null;
      });
      db.exec(`
        CREATE TEMP TRIGGER observe_create AFTER INSERT ON journals
          BEGIN SELECT record_sync_mode(); END;
        CREATE TEMP TRIGGER observe_append AFTER INSERT ON entries
          BEGIN SELECT record_sync_mode(); END;
        CREATE TEMP TRIGGER observe_close AFTER UPDATE OF status ON journals
          BEGIN SELECT record_sync_mode(); END;
      `);
      const journal = "durable";
      await host.createBead({ journal, effects: {} });
      assertEquals(mode(), 1);
      const claim = await host.claim({ journal, worker: "holder", ttlMs: 60_000 });
      assert(claim.status === "held", `Durability claim ${claim.status}`);
      const { epoch } = claim;
      await host.append({
        journal,
        epoch,
        entries: [{ key: [{ name: journal }], kind: "state", payload: 1 }],
      });

      const refused = new HostError("invalid", "Refused durable fixture write");
      const error = assertThrows(
        () =>
          write(() => {
            assertEquals(mode(), 2);
            db.exec("UPDATE journals SET epoch = 99");
            throw refused;
          }, { durable: true }),
        HostError,
        refused.message,
      );
      assert(error === refused, "The durable write must propagate the refusal");
      assertEquals(mode(), 1);
      assertEquals((await host.fold({ journal })).epoch, epoch);

      await host.close({ journal, epoch, status: "done", result: null });
      assertEquals(mode(), 1);
      assertEquals(modes, [2, 1, 2], "Synchronous mode at create, append and close");
    } finally {
      host.closeDatabase();
    }

    const full = openReferenceHost({ path, synchronous: "full" }, [observer]);
    try {
      assert(context);
      assertEquals(context.db.prepare("PRAGMA synchronous").get()?.synchronous, 2);
    } finally {
      full.closeDatabase();
    }
  }));

Deno.test(`fold load for 1,000 turns (full < ${maxFullFoldMs} ms, snapshot tail ≤ ${maxSnapshotEntries} entries)`, () =>
  withWorkers("fold-load-", 45_000, async ({ path, signal }) => {
    const journal = "recovery";
    const fullTurns = 1_000;
    const snapshotTurn = 900;
    const payload = { value: "x".repeat(2 * 1024) };
    const writer = openReferenceHost({ path });
    try {
      await writer.createBead({ journal, effects: {} });
      const claim = await writer.claim({ journal, worker: "builder", ttlMs: 60_000 });
      assert(claim.status === "held", `Recovery claim ${claim.status}`);
      const { epoch } = claim;
      const readEntry = (turn: number): AppendEntry => ({
        key: [{ name: journal }, { name: "turn", id: String(turn) }],
        kind: "read",
        payload,
      });
      const stateKey = [{ name: journal }, { name: "state" }, { name: "completed" }] satisfies Key;
      const initial = await writer.append({ journal, epoch, entries: [readEntry(1)] });
      let read = initial.entries[0].entry;
      let snapshotSeq: number | undefined;
      for (let turn = 1; turn <= fullTurns; turn++) {
        if (turn % 50 === 1) await delay(0, undefined, { signal });
        const entries: AppendEntry[] = [
          {
            key: read.key,
            kind: "delivery",
            answers: read.seq,
            payload: { sets: [{ key: stateKey, value: turn }] },
          },
          { key: stateKey, kind: "state", payload: { value: turn } },
        ];
        // Batch the next read with the current delivery and state to reduce fixture setup time.
        if (turn < fullTurns) entries.push(readEntry(turn + 1));
        const appended = await writer.append({ journal, epoch, entries });
        if (turn === snapshotTurn) snapshotSeq = appended.entries[1].entry.seq;
        if (turn < fullTurns) read = appended.entries[2].entry;
      }
      assert(snapshotSeq !== undefined, "Missing snapshot turn sequence");

      async function measureFold() {
        const reader = openReferenceHost({ path });
        try {
          const started = performance.now();
          const fold = await reader.fold({ journal });
          return { fold, elapsed: performance.now() - started };
        } finally {
          reader.closeDatabase();
        }
      }

      const full = await measureFold();
      assertEquals(full.fold.snapshot, undefined);
      assertEquals(full.fold.entries.length, fullTurns * 3);
      const snapshot = { upTo: snapshotSeq, state: { completed: snapshotTurn } };
      await writer.snapshot({ journal, epoch, ...snapshot });
      const tail = await measureFold();
      console.log(
        `fold turns=${fullTurns} full=${full.elapsed.toFixed(2)}ms entries=${full.fold.entries.length} ` +
          `snapshot=${tail.elapsed.toFixed(2)}ms entries=${tail.fold.entries.length}`,
      );
      assert(full.elapsed < maxFullFoldMs, `Full fold took ${full.elapsed} ms`);
      assert(
        tail.fold.entries.length <= maxSnapshotEntries,
        `Snapshot tail has ${tail.fold.entries.length} entries`,
      );
      assertEquals(tail.fold.snapshot, snapshot);
      assertEquals(tail.fold.head, full.fold.head);
      assertEquals(tail.fold.entries, full.fold.entries.slice(snapshotTurn * 3));
    } finally {
      writer.closeDatabase();
    }
  }));
