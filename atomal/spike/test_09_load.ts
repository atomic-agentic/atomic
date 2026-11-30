import { assert, assertEquals } from "@std/assert";
import { setTimeout as delay } from "node:timers/promises";
import { encodeKey } from "../src/keys.ts";
import { spike, tempDb } from "./harness.ts";
import { barrierReady, runLoadWorker, runMultiRootWorker } from "./testing/multi_root_worker.ts";

// Budget for openRoot and the first completed render, allowing for scheduling under load.
const RECOVERY_LIMIT_MS = 5_000;
const WORKER_LIMIT_MS = 180_000; // Also covers building the journal through 1,000 live iterations.
const LOAD_LIMIT_MS = 120_000;
const RESULTS_PER_WORKER = 250;

function loadWorkerCount(): number {
  const variable = "ATOMAL_LOAD_WORKERS";
  if (Deno.permissions.querySync({ name: "env", variable }).state !== "granted") return 4;
  const raw = Deno.env.get(variable);
  if (raw === undefined) return 4;
  const count = Number(raw);
  assert(Number.isSafeInteger(count) && count >= 1, `Invalid ${variable}: ${raw}`);
  return count;
}

function percentile(sorted: number[], fraction: number): string {
  return sorted[Math.ceil(sorted.length * fraction) - 1].toFixed(3);
}

spike(9, "recover a 1,000-turn journal with and without a snapshot", async () => {
  const db = await tempDb();
  try {
    await db.host.createBead({ journal: "history", effects: {} });
    console.log(`recovery budget declared before the run: ${RECOVERY_LIMIT_MS} ms`);
    await runMultiRootWorker({ mode: "recovery", db: db.path, limitMs: RECOVERY_LIMIT_MS }, WORKER_LIMIT_MS);
  } finally {
    await db.close();
  }
});

spike(9, "several workers append results under the epoch check", async () => {
  const journals = Array.from({ length: loadWorkerCount() }, (_, index) => `load-${index + 1}`);
  const db = await tempDb();
  const start = `${db.dir}/start`;
  const stop = new AbortController();
  const signal = AbortSignal.any([stop.signal, AbortSignal.timeout(LOAD_LIMIT_MS)]);
  const workers: ReturnType<typeof runLoadWorker>[] = [];
  try {
    for (const journal of journals) await db.host.createBead({ journal, effects: {} });
    const readiness = journals.map((journal) => `${db.dir}/${journal}.ready`);
    for (const [index, journal] of journals.entries()) {
      workers.push(runLoadWorker({
        db: db.path,
        journal,
        count: RESULTS_PER_WORKER,
        ready: readiness[index],
        start,
        ttlMs: LOAD_LIMIT_MS,
      }, signal));
    }
    const completed = Promise.all(workers);
    const allReady = async () => {
      while (!(await Promise.all(readiness.map(barrierReady))).every(Boolean)) {
        await delay(5, undefined, { signal });
      }
    };
    await Promise.race([
      allReady(),
      completed.then(() => {
        throw new Error("Load workers exited before the start barrier");
      }),
    ]);
    // All workers hold their claims and have opened their roots before timing starts.
    const started = performance.now();
    await Deno.writeTextFile(start, "");
    const reports = await completed;
    const elapsed = performance.now() - started;
    assert(elapsed < LOAD_LIMIT_MS, `Load took ${elapsed} ms against ${LOAD_LIMIT_MS} ms limit`);

    const entries = db.sql.prepare("SELECT kind, key, epoch, payload FROM entries WHERE journal = ?");
    const bead = db.sql.prepare("SELECT epoch, status, close_result FROM journals WHERE id = ?");
    let total = 0;
    for (const [index, journal] of journals.entries()) {
      const { epoch, latencies } = reports[index];
      assert(Number.isSafeInteger(epoch) && epoch > 0, `${journal}: invalid claim epoch ${epoch}`);
      const row = bead.get(journal);
      assert(row, `${journal}: missing bead`);
      assertEquals(row.epoch, epoch, journal);
      assertEquals(row.status, "closed", journal);
      assert(typeof row.close_result === "string", `${journal}: missing close result`);
      assertEquals(JSON.parse(row.close_result), { status: "done", result: RESULTS_PER_WORKER }, journal);

      const recorded = entries.all(journal);
      for (const entry of recorded) assertEquals(entry.epoch, epoch, `${journal}: ${entry.key}`);
      const results = recorded.filter((entry) => entry.kind === "read");
      assertEquals(results.length, RESULTS_PER_WORKER, journal);
      assertEquals(
        new Map(results.map((entry) => [entry.key, entry.payload])),
        new Map(Array.from({ length: RESULTS_PER_WORKER }, (_, index) => [
          encodeKey([{ name: journal }, { name: "result", id: String(index) }]),
          JSON.stringify({ value: index }),
        ])),
        journal,
      );
      total += results.length;

      assertEquals(latencies.length, RESULTS_PER_WORKER, journal);
      assert(latencies.every((ms) => Number.isFinite(ms) && ms >= 0), `${journal}: invalid append latency`);
      const sorted = latencies.toSorted((a, b) => a - b);
      console.log(
        `${journal} append latency p50=${percentile(sorted, 0.5)}ms p99=${percentile(sorted, 0.99)}ms ` +
          `max=${percentile(sorted, 1)}ms`,
      );
    }
    console.log(
      `throughput workers=${journals.length} results=${total} wall=${elapsed.toFixed(1)}ms ` +
        `rate=${(total * 1_000 / elapsed).toFixed(0)} results/s`,
    );
  } finally {
    stop.abort();
    await Promise.allSettled(workers);
    await db.close();
  }
});
