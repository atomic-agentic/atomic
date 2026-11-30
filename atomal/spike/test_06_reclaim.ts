// Spike test 6: reclaim. A second process reclaims a bead and continues from the same journal and
// the same Codex turn, and the first process's later appends are refused. With the first process
// paused between intent and send, at most one effect is delivered, or the effect parks as
// `outcome_unknown`.
//
// Parts (a) and (b) run pool workers (`pool_worker.ts`) against one SQLite file, and kill or pause
// them with real signals. Part (d) pauses a renderer worker at the effect intent.

import { assert, assertEquals } from "@std/assert";
import type { DatabaseSync } from "node:sqlite";
import type { OutcomePayload, ProposalPayload } from "../src/host.ts";
import { openFakeSink } from "../src/refhost/testing/fake_sink.ts";
import { crashEffectTool } from "./agents/crash_effect.tsx";
import { settledOutput, spike, startWorker, tempDb, type Worker } from "./harness.ts";
import { type PoolArgs, type PoolEvent, type PoolProcess, startPool } from "./pool_worker.ts";

const delay = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function within<T>(promise: Promise<T>, ms: number, what: string): Promise<T> {
  let timer: ReturnType<typeof setTimeout>;
  return Promise.race([
    promise,
    new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(`timed out after ${ms} ms waiting for ${what}`)), ms);
    }),
  ]).finally(() => clearTimeout(timer));
}

interface Row {
  seq: number;
  kind: string;
  key: string;
  epoch: number;
}

function entries(sql: DatabaseSync, journal: string): Row[] {
  return sql.prepare("SELECT seq, kind, key, epoch FROM entries WHERE journal = ? ORDER BY seq").all(
    journal,
  ) as unknown as Row[];
}

function journalRow(sql: DatabaseSync, journal: string) {
  return sql.prepare("SELECT epoch, holder, status, close_result FROM journals WHERE id = ?").get(
    journal,
  ) as {
    epoch: number;
    holder: string | null;
    status: string;
    close_result: string | null;
  };
}

type Computing = Extract<PoolEvent, { event: "computing" }>;

function computing(workers: PoolProcess[]): (Computing & { worker: string })[] {
  return workers.flatMap((w) =>
    w.events.flatMap((e) => (e.event === "computing" ? [{ ...e, worker: w.name }] : []))
  );
}

/** The step number of a read entry's key, `<bead>/work/s<n>`. */
function stepOf(row: Row): number {
  const match = /\/work\/s(\d+)$/.exec(row.key);
  assert(match, `unexpected read key ${row.key}`);
  return Number(match[1]);
}

/** Every recorded read ran exactly once under the epoch it was recorded with, and never after. */
function assertNoRecordedReadRanAgain(sql: DatabaseSync, beads: string[], workers: PoolProcess[]): void {
  const runs = computing(workers);
  for (const bead of beads) {
    for (const read of entries(sql, bead).filter((r) => r.kind === "read")) {
      const n = stepOf(read);
      const of = runs.filter((r) => r.bead === bead && r.step === n);
      assertEquals(
        of.filter((r) => r.epoch === read.epoch).length,
        1,
        `${read.key} ran once under @${read.epoch}`,
      );
      assertEquals(of.filter((r) => r.epoch > read.epoch), [], `${read.key} ran again after it was recorded`);
    }
  }
}

/** SIGSTOP, then make sure the stopped process holds no SQLite write lock; if it does, let it go on a little. */
async function pauseOutsideWrites(worker: PoolProcess, sql: DatabaseSync): Promise<void> {
  for (let attempt = 0; attempt < 50; attempt++) {
    worker.pause();
    await delay(20);
    try {
      sql.exec("PRAGMA busy_timeout = 0");
      sql.exec("BEGIN IMMEDIATE");
      sql.exec("ROLLBACK");
      return;
    } catch {
      worker.resume();
      await delay(30);
    } finally {
      sql.exec("PRAGMA busy_timeout = 5000");
    }
  }
  throw new Error(`${worker.name} kept the database locked`);
}

const STEPS = 4;
const expected = (bead: string) => ({ status: "done", result: { bead, total: (STEPS * (STEPS + 1)) / 2 } });

spike(
  6,
  "reclaim (a): two pool workers drain six beads; a SIGKILLed worker's beads are reclaimed and continued from their journals",
  async () => {
    const started = performance.now();
    const db = await tempDb();
    const beads = Array.from({ length: 6 }, (_, i) => `bead-${i + 1}`);
    const workers: PoolProcess[] = [];
    try {
      for (const bead of beads) await db.host.createBead({ journal: bead, effects: {} });
      const args: Omit<PoolArgs, "worker"> = {
        db: db.path,
        limit: 2,
        ttlMs: 1_500,
        pollMs: 100,
        steps: STEPS,
        stepMs: 250,
      };
      const first = startPool({ ...args, worker: "pool-a" });
      const second = startPool({ ...args, worker: "pool-b" });
      workers.push(first, second);

      // Mid-run: the first worker holds a bead with a read recorded under its claim.
      await first.next((e) => e.event === "computing" && e.step >= 2, 30_000);
      assertEquals((await first.kill()).signal, "SIGKILL");
      const killedAt = performance.now();
      const held = db.sql.prepare(
        "SELECT id, epoch FROM journals WHERE status = 'open' AND holder = 'pool-a'",
      )
        .all() as { id: string; epoch: number }[];
      assert(held.length > 0, "the killed worker held a bead");
      const before = new Map(held.map(({ id }) => [id, entries(db.sql, id)]));
      assert(
        [...before.values()].some((rows) => rows.some((r) => r.kind === "read")),
        "with a recorded read",
      );

      const status = await within(second.exit, 60_000, "the second worker to drain the beads");
      assertEquals(status.code, 0, await second.stderr());
      assertEquals(second.events.at(-1), { event: "drained" });

      // Every bead closed once, with its result.
      for (const bead of beads) {
        const row = journalRow(db.sql, bead);
        assertEquals(row.status, "closed", bead);
        assertEquals(JSON.parse(row.close_result!), expected(bead), bead);
        const closes = workers.flatMap((w) => w.events).filter((e) =>
          e.event === "claim-closed" && e.bead === bead
        );
        assert(closes.length <= 1, `${bead} closed ${closes.length} times`);
      }

      // The second worker reclaimed every bead the first held, under a new epoch, and continued it
      // from its journal: the recovered root started at the recorded head, and kept every entry.
      for (const { id, epoch } of held) {
        const reclaim = second.events.find((e) => e.event === "claim-held" && e.bead === id);
        assert(reclaim?.event === "claim-held", `${id} was reclaimed by the second worker`);
        assert(reclaim.epoch > epoch, `${id} reclaimed under a new epoch`);
        const recorded = before.get(id)!;
        assertEquals(reclaim.head, recorded.at(-1)?.seq ?? 0, `${id} recovered from its recorded head`);
        assertEquals(entries(db.sql, id).slice(0, recorded.length), recorded, `${id} kept its journal`);
        const closed = second.events.find((e) => e.event === "claim-closed" && e.bead === id);
        assert(
          closed?.event === "claim-closed" && closed.epoch === reclaim.epoch,
          `${id} closed by the reclaimer`,
        );
        assertEquals(journalRow(db.sql, id).holder, "pool-b");
      }
      assertNoRecordedReadRanAgain(db.sql, beads, workers);
      for (const bead of beads) {
        assertEquals(
          entries(db.sql, bead).filter((r) => r.kind === "read").map(stepOf),
          Array.from({ length: STEPS }, (_, i) => i + 1),
          `${bead} recorded each read once`,
        );
      }
      console.log(
        `reclaim (a): killed holding ${held.map((h) => h.id).join(",")} after ` +
          `${(killedAt - started).toFixed(0)} ms; drained in ${(performance.now() - started).toFixed(0)} ms`,
      );
    } finally {
      for (const worker of workers) await worker.kill();
      await db.close();
    }
  },
);

spike(
  6,
  "reclaim (b): a holder paused past its lease is reclaimed; its appends after the reclaim are refused and it stops",
  async () => {
    const started = performance.now();
    const db = await tempDb();
    const bead = "paused";
    const workers: PoolProcess[] = [];
    try {
      await db.host.createBead({ journal: bead, effects: {} });
      const args: Omit<PoolArgs, "worker"> = {
        db: db.path,
        limit: 1,
        ttlMs: 1_200,
        pollMs: 100,
        steps: STEPS,
        stepMs: 600,
      };
      const first = startPool({ ...args, worker: "pool-a" });
      workers.push(first);

      // Paused with its first read recorded and its second in flight.
      await first.next((e) => e.event === "computing" && e.step === 2, 30_000);
      await pauseOutsideWrites(first, db.sql);
      const pausedAt = performance.now();
      const frozen = entries(db.sql, bead);
      assertEquals(frozen.map((r) => `${r.kind} ${r.key} @${r.epoch}`), ["read paused/work/s1 @1"]);

      // A second worker reclaims the bead once the paused holder's lease runs out.
      const second = startPool({ ...args, worker: "pool-b" });
      workers.push(second);
      const reclaim = await second.next((e) => e.event === "claim-held" && e.bead === bead, 30_000);
      assert(reclaim.event === "claim-held");
      assertEquals(reclaim.epoch, 2);
      assertEquals(reclaim.head, frozen.at(-1)!.seq);
      const reclaimedAt = performance.now();

      first.resume();
      const refused = await first.next((e) =>
        e.event === "refused" && e.method === "append" && e.journal === bead
      );
      assert(
        refused.event === "refused" && refused.epoch === 1,
        "the first worker's late append was refused",
      );
      const lost = await first.next((e) => e.event === "claim-lost" && e.bead === bead);
      assert(lost.event === "claim-lost" && lost.epoch === 1);

      const [a, b] = await within(Promise.all([first.exit, second.exit]), 60_000, "both workers to exit");
      assertEquals(b.code, 0, await second.stderr());
      assertEquals(a.code, 0, await first.stderr());

      // From the database: nothing under the first worker's epoch was recorded after the pause, and
      // the second worker finished the bead under its own.
      const rows = entries(db.sql, bead);
      assertEquals(rows.filter((r) => r.epoch === 1), frozen, "nothing the first appended after the reclaim");
      assert(rows.filter((r) => r.epoch !== 1).every((r) => r.epoch === 2 && r.seq > frozen.at(-1)!.seq));
      const row = journalRow(db.sql, bead);
      assertEquals(row.holder, "pool-b");
      assertEquals(row.epoch, 2);
      assertEquals(JSON.parse(row.close_result!), expected(bead));

      // The first worker stopped: after the loss it computed nothing more and closed nothing.
      const afterLoss = first.events.slice(first.events.indexOf(lost) + 1);
      assertEquals(afterLoss.filter((e) => e.event === "computing" || e.event === "claim-closed"), []);
      assertEquals(first.events.filter((e) => e.event === "claim-closed"), []);
      assertEquals(first.events.at(-1), { event: "drained" });
      // The second worker recomputed only the read that was cut off.
      assertEquals(
        second.events.flatMap((e) => (e.event === "computing" ? [e.step] : [])),
        [2, 3, 4],
      );
      assertNoRecordedReadRanAgain(db.sql, [bead], workers);
      console.log(
        `reclaim (b): paused ${(reclaimedAt - pausedAt).toFixed(0)} ms until the reclaim; ` +
          `total ${(performance.now() - started).toFixed(0)} ms`,
      );
    } finally {
      for (const worker of workers) {
        worker.resume();
        await worker.kill();
      }
      await db.close();
    }
  },
);

spike(
  6,
  "reclaim (c): a reclaimed bead continues from the same Codex turn",
  () => {
    // Needs a <CodexAgent> on this host and a build with Codex inside: a holder killed mid-turn is
    // reclaimed, and the new holder's turn forks the thread at the last recorded turn and resets
    // the worktree to its commit.
    return Promise.reject(new Error("not written yet"));
  },
  {
    blocked: "<CodexAgent> does not exist on this host yet (the reference host serves no turn) " +
      "and no build with Codex inside exists",
  },
);

spike(
  6,
  "reclaim (d): with the first holder paused between intent and send, at most one effect is delivered or it parks as outcome_unknown",
  async () => {
    const db = await tempDb();
    const bead = "paused-effect";
    const tool = { name: crashEffectTool.name, path: `${db.dir}/sink.sqlite`, dedupesById: false };
    const workers: Worker[] = [];
    try {
      using sink = {
        ...openFakeSink(tool.path, tool),
        [Symbol.dispose]() {
          this.close();
        },
      };
      await db.host.createBead({ journal: bead, effects: { [tool.name]: { max: 1 } } });
      const args = {
        db: db.path,
        journal: bead,
        agent: new URL("./agents/crash_effect.tsx", import.meta.url).href + "#CrashEffect",
        ttlMs: 1_200,
        tools: [tool],
      };
      const failpoint = { name: "effect:after-intent", action: "stop" } as const;
      const first = startWorker({ ...args, worker: "paused-holder", failpoint });
      workers.push(first);
      assertEquals(await first.next(({ event }) => event === "effect-failpoint"), {
        event: "effect-failpoint",
        at: failpoint,
      });

      // Verify that the stopped process left the write transaction before trying to reclaim.
      db.sql.exec("PRAGMA busy_timeout = 0");
      try {
        db.sql.exec("BEGIN IMMEDIATE");
        db.sql.exec("ROLLBACK");
      } finally {
        db.sql.exec("PRAGMA busy_timeout = 5000");
      }
      const frozen = await db.host.fold({ journal: bead });
      assertEquals(frozen.epoch, 1);
      const rows = await db.host.ledger(bead);
      assertEquals(rows.length, 1);
      const [intent] = rows;
      assertEquals(intent.stage, "intent");
      assertEquals(frozen.entries.map(({ kind }) => kind), ["proposal"]);
      const [proposal] = frozen.entries;
      assertEquals(proposal.key, intent.key);
      assertEquals((proposal.payload as unknown as ProposalPayload).operationId, intent.operationId);
      assertEquals(sink.total(), 0);

      const second = startWorker({ ...args, worker: "reclaimed-holder" });
      workers.push(second);
      const finished = await within(second.exit, 15_000, "the second effect holder to finish");
      assertEquals(finished.code, 0, await second.stderr());
      const held = second.events.find(({ event }) => event === "held");
      assert(held?.event === "held", "the second worker must hold the journal");
      assertEquals(held.epoch, 2);
      assertEquals(second.events.at(-1), { event: "closed", status: "done" });
      assertEquals(settledOutput(second), { status: "unknown" });

      // A non-deduplicating sink makes even a late resend observable as a new delivery.
      assertEquals(await db.host.ledger(bead), [{ ...intent, stage: "unknown" }]);
      const reclaimed = await db.host.fold({ journal: bead });
      assertEquals(reclaimed.entries.slice(0, frozen.entries.length), frozen.entries);
      const outcomes = reclaimed.entries.filter(({ kind }) => kind === "outcome");
      assertEquals(outcomes.length, 1);
      const [outcome] = outcomes;
      assertEquals(outcome.key, intent.key);
      assertEquals(outcome.epoch, held.epoch);
      assert([frozen.head, outcome.seq].includes(held.head), `unexpected recovery head ${held.head}`);
      const payload = outcome.payload as unknown as OutcomePayload;
      assert(typeof payload.outcomeId === "string" && payload.outcomeId !== "");
      assertEquals(payload, {
        outcomeId: payload.outcomeId,
        status: "unknown",
        reason: "Effect delivery could not be confirmed",
      });
      assertEquals(sink.count(intent.operationId), 0);
      const closed = journalRow(db.sql, bead);
      assertEquals(closed, {
        epoch: 2,
        holder: second.name,
        status: "closed",
        close_result: JSON.stringify({ status: "done", result: { status: "unknown" } }),
      });

      first.resume();
      const stale = await within(first.exit, 10_000, "the resumed effect holder to lose its claim");
      assertEquals(stale.code, 3, await first.stderr());
      assertEquals(first.events.find(({ event }) => event === "lost"), {
        event: "lost",
        code: "stale-epoch",
        reason: `Epoch 1 is stale for journal ${bead}`,
      });
      assertEquals(await db.host.fold({ journal: bead }), reclaimed);
      assertEquals(journalRow(db.sql, bead), closed);
      assertEquals(sink.count(intent.operationId), 0, "the resumed holder sent nothing after reclaim");
      assertEquals(sink.total(), 0);
    } finally {
      for (const worker of workers) await worker.kill();
      await db.close();
    }
  },
);
