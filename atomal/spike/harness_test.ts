// The harness itself: a renderer worker on the reference host runs an agent to the end, and a
// second worker reclaims a journal from a killed one and finishes it from the same journal.

import { assert, assertEquals } from "@std/assert";
import { settledOutput, startWorker, tempDb } from "./harness.ts";

const agent = new URL("./agents/smoke.tsx", import.meta.url).href + "#Smoke";

function rows(sql: import("node:sqlite").DatabaseSync, journal: string): string[] {
  return sql.prepare("SELECT kind, key, epoch FROM entries WHERE journal = ? ORDER BY seq").all(journal)
    .map((r) => `${r.kind} ${r.key} @${r.epoch}`);
}

Deno.test({
  name: "harness: a renderer worker runs an agent on the reference host and closes its journal",
  sanitizeOps: false,
  sanitizeResources: false,
  fn: async () => {
    const db = await tempDb();
    try {
      await db.host.createBead({ journal: "smoke", effects: {} });
      const worker = startWorker({
        db: db.path,
        journal: "smoke",
        worker: "w1",
        agent,
        props: { pauseMs: 30 },
        ttlMs: 2_000,
      });
      const status = await worker.exit;
      assertEquals(status.code, 0, await worker.stderr());
      assertEquals(settledOutput(worker), { first: 1, second: 2 });
      assertEquals(worker.events.at(-1), { event: "closed", status: "done" });
      assertEquals(rows(db.sql, "smoke"), [
        "read smoke/main/first @1",
        "timer smoke/main/pause @1",
        "read smoke/main/second @1",
        "settle smoke/main/$settle @1",
        "settle smoke/$settle @1",
      ]);
    } finally {
      await db.close();
    }
  },
});

Deno.test({
  name: "harness: a killed worker's journal is reclaimed by a second process and finished once",
  sanitizeOps: false,
  sanitizeResources: false,
  fn: async () => {
    const db = await tempDb();
    try {
      await db.host.createBead({ journal: "smoke", effects: {} });
      const args = { db: db.path, journal: "smoke", agent, props: { pauseMs: 60_000 }, ttlMs: 600 };
      const first = startWorker({ ...args, worker: "w1" });
      await first.next((e) => e.event === "rendered");
      // Killed while it waits on a timer that will not fire for a minute.
      const armed = () => db.sql.prepare("SELECT count(*) AS n FROM timers").get()!.n === 1;
      for (let i = 0; i < 300 && !armed(); i++) await new Promise((r) => setTimeout(r, 10));
      const killed = await first.kill();
      assertEquals(killed.signal, "SIGKILL");
      assertEquals(rows(db.sql, "smoke"), ["read smoke/main/first @1"]);
      // The timer is due now, so the second holder can finish.
      db.sql.prepare("UPDATE timers SET fire_at = 0").run();

      const second = startWorker({ ...args, worker: "w2" });
      const status = await second.exit;
      assertEquals(status.code, 0, await second.stderr());
      const held = second.events.find((e) => e.event === "held");
      assertEquals(held?.event === "held" && held.epoch, 2);
      assertEquals(settledOutput(second), { first: 1, second: 2 });
      // The timer entry is the host's: it carries whichever epoch the journal had when it fired.
      assertEquals(rows(db.sql, "smoke").map((r) => r.replace(/^timer (\S+) @\d+$/, "timer $1")), [
        "read smoke/main/first @1",
        "timer smoke/main/pause",
        "read smoke/main/second @2",
        "settle smoke/main/$settle @2",
        "settle smoke/$settle @2",
      ]);
    } finally {
      await db.close();
    }
  },
});

Deno.test({
  name: "harness: a named kill point stops the worker right after the entry it names is recorded",
  sanitizeOps: false,
  sanitizeResources: false,
  fn: async () => {
    const db = await tempDb();
    try {
      await db.host.createBead({ journal: "smoke", effects: {} });
      const args = { db: db.path, journal: "smoke", agent, props: { pauseMs: 0 }, ttlMs: 300 };
      const first = startWorker({
        ...args,
        worker: "w1",
        kill: { when: "after", kind: "read", keyPrefix: "smoke/main/second" },
      });
      assertEquals((await first.exit).signal, "SIGKILL");
      assertEquals(rows(db.sql, "smoke").filter((r) => !r.startsWith("timer")), [
        "read smoke/main/first @1",
        "read smoke/main/second @1",
      ]);
      const second = startWorker({ ...args, worker: "w2" });
      assertEquals((await second.exit).code, 0, await second.stderr());
      assertEquals(settledOutput(second), { first: 1, second: 2 });
      assertEquals(rows(db.sql, "smoke").filter((r) => r.startsWith("read")).length, 2, "no read ran twice");
    } finally {
      await db.close();
    }
  },
});

Deno.test({
  name: "harness: a recorded settlement waits for the recovering tree to commit before close",
  sanitizeOps: false,
  sanitizeResources: false,
  fn: async () => {
    const db = await tempDb();
    const journal = "delayed-commit";
    const audit = `${db.dir}/commit`;
    let worker: ReturnType<typeof startWorker> | undefined;
    try {
      await db.host.createBead({ journal, effects: {} });
      const first = await db.host.claim({ journal, worker: "expired", ttlMs: 1 });
      assert(first.status === "held");
      await db.host.append({
        journal,
        epoch: first.epoch,
        entries: [{
          key: [{ name: journal }, { name: "$settle" }],
          kind: "settle",
          payload: { status: "done", output: "recorded" },
        }],
      });
      await Deno.writeTextFile(audit, "");
      worker = startWorker({
        db: db.path,
        journal,
        worker: "recovery",
        agent: new URL("./testing/delayed_commit.tsx", import.meta.url).href + "#DelayedCommit",
        props: { audit },
        ttlMs: 500,
      });
      await worker.next((event) => event.event === "closed");
      assertEquals((await worker.exit).code, 0, await worker.stderr());
      assertEquals(await Deno.readTextFile(audit), "committed");
      assertEquals(settledOutput(worker), "recorded");
      assertEquals(rows(db.sql, journal), [`settle ${journal}/$settle @1`]);
    } finally {
      await worker?.kill();
      await db.close();
    }
  },
});
