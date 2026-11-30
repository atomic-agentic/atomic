import { assert, assertEquals } from "@std/assert";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { encodeKey } from "../keys.ts";
import { openReferenceHost } from "./sqlite_host.ts";
import { type Child, computationLog, kill, waitForExit, withWorkers } from "./testing/kill_worker.ts";
import { type Computation, expectedState, foldState, makePlan, readKey } from "./testing/scripted_agent.ts";

function setting(variable: string, fallback: number, min: number, max: number): number {
  if (Deno.permissions.querySync({ name: "env", variable }).state !== "granted") return fallback;
  const raw = Deno.env.get(variable);
  if (raw === undefined) return fallback;
  const value = Number(raw);
  assert(
    raw.trim() !== "" && Number.isInteger(value) && value >= min && value <= max,
    `Invalid ${variable}: ${raw}`,
  );
  return value;
}

function random(seed: number): () => number {
  return () => {
    seed = (seed + 0x6d2b79f5) >>> 0;
    let bits = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    bits ^= bits + Math.imul(bits ^ (bits >>> 7), 61 | bits);
    return ((bits ^ (bits >>> 14)) >>> 0) / 2 ** 32;
  };
}

async function attemptsByRead(dir: string, workers: Child[]) {
  const attempts = new Map<string, (Computation & { worker: string })[]>();
  for (const { name, status } of workers) {
    assert(status, `Missing exit status for ${name}`);
    const killed = status.signal === "SIGKILL";
    const lines = (await Deno.readTextFile(computationLog(dir, name))).split("\n");
    const tail = lines.pop();
    // A signal can interrupt the append of the last audit line. The read append only follows a flush.
    if (!killed) assertEquals(tail, "", `Incomplete computation log for ${name}`);
    for (const line of lines) {
      const computation = JSON.parse(line) as Computation;
      const key = encodeKey(readKey(computation.step));
      const entry = { ...computation, worker: name };
      const previous = attempts.get(key);
      if (previous) previous.push(entry);
      else attempts.set(key, [entry]);
    }
  }
  return attempts;
}

Deno.test("random SIGKILLs preserve the reference host journal and folded state", async () => {
  const seed = setting("ATOMAL_KILL_SEED", 0x6b696c6c, 0, 0xffffffff);
  const targetKills = setting("ATOMAL_KILLS", 25, 1, Number.MAX_SAFE_INTEGER);
  console.log(`random kill seed=${seed} targetKills=${targetKills}`);
  const next = random(seed);
  const journals = Array.from({ length: 6 }, (_, index) => `journal-${index + 1}`);
  const ttlMs = 2_000;
  const timeoutMs = targetKills > 25 ? 120_000 : 90_000;
  const started = performance.now();

  await withWorkers("random-kill-", timeoutMs, async ({ dir, path, signal, spawn }) => {
    const host = openReferenceHost({ path });
    try {
      for (const journal of journals) await host.createBead({ journal, effects: {} });
      const workers: Child[] = [];
      function replacement() {
        const name = `kill-${workers.length + 1}`;
        const offset = workers.length % journals.length;
        const claimOrder = [...journals.slice(offset), ...journals.slice(0, offset)];
        Deno.writeTextFileSync(computationLog(dir, name), "", { createNew: true });
        const child = spawn(name, [path, name, JSON.stringify(claimOrder), String(ttlMs)]);
        workers.push(child);
        return child;
      }

      const pool = Array.from({ length: 3 }, replacement);
      const killTimes = new Map<string, number>();
      while (
        !(await Promise.all(pool.map(({ name }) => Deno.stat(computationLog(dir, name))))).every(({ size }) =>
          size > 0
        )
      ) {
        for (const { name, status } of pool) {
          assert(!status, `${name} exited before computing its first read: ${JSON.stringify(status)}`);
        }
        await delay(5, undefined, { signal });
      }
      for (let count = 0; count < targetKills; count++) {
        await delay(20 + Math.floor(next() * 46), undefined, { signal });
        for (const { name, status } of pool) {
          if (status) {
            assert(status.success, `${name} exited before kill ${count + 1}: ${JSON.stringify(status)}`);
          }
        }
        const live = pool.filter((worker) => worker.status === undefined);
        assert(live.length > 0, `Journals drained before kill ${count + 1} of ${targetKills}`);
        const victim = live[Math.floor(next() * live.length)];
        const killTime = Date.now();
        kill(victim);
        const [status] = await waitForExit([victim], signal);
        assertEquals(status.signal, "SIGKILL", `${victim.name} exit status: ${JSON.stringify(status)}`);
        killTimes.set(victim.name, killTime);
        pool[pool.indexOf(victim)] = replacement();
      }
      for (const status of await waitForExit(pool, signal)) {
        assert(status.success, `Surviving worker failed: ${JSON.stringify(status)}`);
      }

      const attempts = await attemptsByRead(dir, workers);
      let reclaims = 0;
      let entryCount = 0;
      let recomputations = 0;
      let recoveredDeliveries = 0;
      const database = new DatabaseSync(path, { readOnly: true });
      try {
        const closure = database.prepare("SELECT status, close_result FROM journals WHERE id = ?");
        for (const journal of journals) {
          signal.throwIfAborted();
          const plan = makePlan(journal);
          const expected = expectedState(plan);
          const closed = closure.get(journal);
          assert(closed && typeof closed.close_result === "string", `Missing closing result for ${journal}`);
          assertEquals(closed.status, "closed", journal);
          assertEquals(JSON.parse(closed.close_result), { status: "done", result: expected }, journal);

          const full = await host.fold({ journal, after: 0 });
          const folded = await host.fold({ journal });
          assert(folded.snapshot, `Missing snapshot for ${journal}`);
          const { upTo, state } = folded.snapshot;
          const prefix = full.entries.filter((entry) => entry.seq <= upTo);
          assertEquals(prefix.at(-1)?.seq, upTo, journal);
          assertEquals(state, foldState({ ...full, entries: prefix }), journal);
          assertEquals(folded.entries, full.entries.slice(prefix.length), journal);
          assertEquals(folded.head, full.head, journal);
          assertEquals(foldState(folded), expected, journal);
          assertEquals(foldState(full), expected, journal);

          let lastSeq = 0;
          let lastEpoch = 0;
          for (const { seq, epoch } of full.entries) {
            assert(seq > lastSeq, `${journal} has out-of-order seq ${seq} after ${lastSeq}`);
            assert(
              epoch >= lastEpoch && epoch <= full.epoch,
              `${journal} has out-of-order epoch ${epoch} at ${seq}`,
            );
            lastSeq = seq;
            lastEpoch = epoch;
          }
          const reads = full.entries.filter((entry) => entry.kind === "read");
          const deliveries = full.entries.filter((entry) => entry.kind === "delivery");
          assertEquals(reads.map(({ key }) => key), plan.map(readKey), journal);
          assertEquals(deliveries.map(({ answers }) => answers), reads.map(({ seq }) => seq), journal);
          assertEquals(full.entries.length, reads.length + deliveries.length, journal);

          for (const [index, read] of reads.entries()) {
            const delivery = deliveries[index];
            assert(delivery.seq > read.seq, `${journal} recorded delivery before read ${read.seq}`);
            if (delivery.epoch > read.epoch) recoveredDeliveries++;
            const key = encodeKey(read.key);
            const computed = attempts.get(key);
            assert(computed, `Missing computation log for ${key}`);
            computed.sort((a, b) => a.epoch - b.epoch);
            assertEquals(new Set(computed.map(({ epoch }) => epoch)).size, computed.length, key);
            assertEquals(computed.filter(({ epoch }) => epoch === read.epoch).length, 1, key);
            for (const [attemptIndex, attempt] of computed.entries()) {
              assertEquals(read.payload, { value: attempt.value }, key);
              assert(
                attempt.foldHead < read.seq,
                `${attempt.worker} recomputed ${key} after folding its recorded read`,
              );
              assert(
                attempt.epoch <= read.epoch,
                `${attempt.worker} recomputed ${key} after it was recorded`,
              );
              if (attempt.epoch < read.epoch) {
                const killTime = killTimes.get(attempt.worker);
                assert(
                  killTime !== undefined,
                  `${attempt.worker} lost an unrecorded computation of ${key} without SIGKILL`,
                );
                assert(
                  attempt.computedAt <= killTime && killTime <= computed[attemptIndex + 1].computedAt,
                  `SIGKILL did not fall between computations of ${key} starting with ${attempt.worker}`,
                );
                recomputations++;
              }
            }
            attempts.delete(key);
          }
          reclaims += full.epoch - 1;
          entryCount += full.entries.length;
        }
      } finally {
        database.close();
      }
      assertEquals([...attempts.keys()], [], "Audit contained computations outside the journal plans");
      assert(reclaims > 0, "Expected at least one journal reclaim");
      console.log(
        `random kill seed=${seed} kills=${targetKills} reclaims=${reclaims} entries=${entryCount} ` +
          `recomputations=${recomputations} recoveredDeliveries=${recoveredDeliveries} ` +
          `wallMs=${(performance.now() - started).toFixed(0)}`,
      );
    } finally {
      host.closeDatabase();
    }
  });
});
