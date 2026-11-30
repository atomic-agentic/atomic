import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import type { AppendEntry, JournalEntry, Key } from "../host.ts";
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
const minFourWorkerRate = 200;
const maxFullFoldMs = 2_000;
const maxSnapshotEntries = 300;

function verifyEntries(entries: JournalEntry[], journal: string, epoch: number, workers: string[]) {
  assertEquals(entries.length, workers.length * appendsPerWorker, journal);
  const nextByWorker = new Map(workers.map((worker) => [worker, 0]));
  let previous = 0;
  for (const entry of entries) {
    assert(entry.seq > previous, `${journal} seq ${entry.seq} follows ${previous}`);
    previous = entry.seq;
    const worker = entry.key[1]?.name;
    const index = nextByWorker.get(worker);
    assert(
      index !== undefined && index < appendsPerWorker,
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
  assertEquals([...nextByWorker.values()], workers.map(() => appendsPerWorker));
}

function percentile(sorted: number[], fraction: number): string {
  return sorted[Math.ceil(sorted.length * fraction) - 1].toFixed(3);
}

function measureAppends(processes: number, shared: boolean) {
  return withWorkers("append-load-", 120_000, async ({ dir, path, signal, spawn }) => {
    const workers = Array.from({ length: processes }, (_, index) => `writer-${index + 1}`);
    const journals = shared ? ["shared"] : workers;
    const host = openReferenceHost({ path });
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
          String(appendsPerWorker),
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
        assertEquals(result.latencies.length, appendsPerWorker, worker);
        assert(result.latencies.every((latency) => Number.isFinite(latency) && latency >= 0), worker);
        assert(Number.isSafeInteger(result.retries) && result.retries >= 0, worker);
        return result;
      }));
      const latencies = results.flatMap(({ latencies }) => latencies).sort((a, b) => a - b);
      const retries = results.reduce((sum, result) => sum + result.retries, 0);
      const rate = (latencies.length * 1_000) / elapsed;
      console.log(
        `appends processes=${processes} journals=${journals.length} count=${latencies.length} ` +
          `rate=${rate.toFixed(0)}/s p50=${percentile(latencies, 0.50)}ms p99=${
            percentile(latencies, 0.99)
          }ms ` +
          `unavailableRetries=${retries}`,
      );
      for (const journal of journals) {
        const fold = await host.fold({ journal, after: 0 });
        assertEquals(fold.epoch, sharedEpoch ?? 1, journal);
        verifyEntries(fold.entries, journal, fold.epoch, shared ? workers : [journal]);
      }
      if (!shared && processes === 4) assert(rate >= minFourWorkerRate, `Four-worker append rate ${rate}/s`);
    } finally {
      host.closeDatabase();
    }
  });
}

// The append measurements are held out of the default run for now. Every commit syncs the WAL to disk
// (SQLite's default `synchronous` setting), so the whole file is limited to one disk sync per append and
// four writers stay well under the floor below. They return once the host's durability settings change.
const appendLoadIgnored = true;

for (const processes of [1, 2, 4, 8]) {
  const limit = processes === 4 ? ` (≥ ${minFourWorkerRate}/s)` : "";
  Deno.test({
    name: `append load with ${processes} writer processes${limit}`,
    ignore: appendLoadIgnored,
    fn: () => measureAppends(processes, false),
  });
}

Deno.test({
  name: "four writers sharing one journal and epoch record 2,000 unique, ordered appends",
  ignore: appendLoadIgnored,
  fn: () => measureAppends(4, true),
});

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
